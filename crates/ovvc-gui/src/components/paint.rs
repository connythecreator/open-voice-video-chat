//! The primitive layer a custom-painted component is built on.
//!
//! Components that draw themselves (an avatar tile, a meter, a badge) still
//! need a rectangle and a painter. These wrappers are the only place a screen
//! is allowed to ask for one: the allocation and the paint call are named here
//! so the guard can keep them out of the screens without hiding what a custom
//! component does.

use egui::{InnerResponse, Layout, Rect, Response, Sense, Ui, UiBuilder, Vec2};

/// Reject a non-finite or negative measurement before it reaches layout.
///
/// A NaN or infinity from a calculation can make every later rectangle NaN and
/// blank the frame, so a component clamps its own inputs at the boundary.
pub fn finite(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Clamp both axes of a size before measuring with it.
pub fn finite_size(size: Vec2) -> Vec2 {
    egui::vec2(finite(size.x), finite(size.y))
}

/// Reserve an exact rectangle for a self-painted component.
pub fn allocate_exact_size(ui: &mut Ui, size: Vec2, sense: Sense) -> (Rect, Response) {
    ui.allocate_exact_size(finite_size(size), sense)
}

/// Reserve a rectangle that fills the available width and has `height`.
pub fn allocate_width(ui: &mut Ui, height: f32, sense: Sense) -> (Rect, Response) {
    allocate_exact_size(ui, egui::vec2(ui.available_width(), height), sense)
}

/// The painter for a component that draws itself.
pub fn painter(ui: &Ui) -> &egui::Painter {
    ui.painter()
}

/// A child UI with its own builder; the component owns the inset.
pub fn new_child(ui: &mut Ui, builder: UiBuilder) -> Ui {
    ui.new_child(builder)
}

/// A scoped child UI with its own builder.
pub fn scope_builder<R>(
    ui: &mut Ui,
    builder: UiBuilder,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    ui.scope_builder(builder, add_contents)
}

/// A scoped group that inherits the parent builder.
pub fn scope<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.scope(add_contents)
}

/// A sub-UI of a given size and layout.
pub fn allocate_ui_with_layout<R>(
    ui: &mut Ui,
    size: Vec2,
    layout: Layout,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    ui.allocate_ui_with_layout(size, layout, add_contents)
}

/// A fixed-width child, used for the transcript's text column.
pub fn set_width(ui: &mut Ui, width: f32) {
    ui.set_width(width);
}

/// Give a child at least this size.
pub fn set_min_size(ui: &mut Ui, size: Vec2) {
    ui.set_min_size(size);
}

/// Split a UI into `columns` child UIs.
pub fn columns<R>(ui: &mut Ui, columns: usize, add_contents: impl FnOnce(&mut [Ui]) -> R) -> R {
    ui.columns(columns, add_contents)
}

/// A child that justifies its single child in both axes.
pub fn centered_justified<R>(
    ui: &mut Ui,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    ui.centered_and_justified(add_contents)
}

/// Reserve the hit rectangle for a self-painted control.
pub fn interact(ui: &Ui, rect: Rect, id: egui::Id, sense: Sense) -> Response {
    ui.interact(rect, id, sense)
}

/// The id scope of the current component, for a stable per-item id.
pub fn scope_id(ui: &Ui) -> egui::Id {
    ui.scope_id()
}

/// Keep a row at a minimum height without letting its children grow it.
pub fn set_min_height(ui: &mut Ui, height: f32) {
    ui.set_min_height(finite(height));
}

pub fn set_min_width(ui: &mut Ui, width: f32) {
    ui.set_min_width(finite(width));
}

pub fn set_max_width(ui: &mut Ui, width: f32) {
    ui.set_max_width(finite(width));
}

/// The visuals a component may restyle for its own children only.
pub fn visuals_mut(ui: &mut Ui) -> &mut egui::Visuals {
    ui.visuals_mut()
}

/// Scroll the enclosing component so `rect` is visible.
pub fn scroll_to_rect(ui: &Ui, rect: Rect, align: Option<egui::Align>) {
    ui.scroll_to_rect(rect, align);
}

/// Advance the cursor past a rectangle a component painted itself.
pub fn advance_cursor_after_rect(ui: &mut Ui, rect: Rect) -> egui::Id {
    ui.advance_cursor_after_rect(rect)
}

/// Declare the horizontal gap between children of the current component.
pub fn row_gap(ui: &mut Ui, gap: f32) {
    ui.spacing_mut().item_spacing.x = finite(gap);
}

/// Declare the vertical gap between children of the current component.
pub fn column_gap(ui: &mut Ui, gap: f32) {
    ui.spacing_mut().item_spacing.y = finite(gap);
}

/// Declare both axes' gap for the current component.
pub fn gap(ui: &mut Ui, gap: impl Into<Vec2>) {
    ui.spacing_mut().item_spacing = finite_size(gap.into());
}

/// The scrollbar style for the current component.
pub fn scroll_style(ui: &mut Ui) -> &mut egui::style::ScrollStyle {
    &mut ui.spacing_mut().scroll
}
