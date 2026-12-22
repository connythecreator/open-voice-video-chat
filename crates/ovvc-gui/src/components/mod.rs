//! Composable UI assemblies.
//!
//! `widgets` paints the primitives (icon buttons, framed fields, rules).
//! This module is the layer above it: small, reusable components that own
//! their behaviour and their layout.
//!
//! The rule is that a component owns the parts a screen should not have to
//! repeat: text measurement and wrapping ([`text`]), button label policy
//! ([`Button`]), the lifetime of a menu popup ([`menu`]), the spacing of a row
//! ([`containers`]), and the size of a field ([`TextField`]). A screen passes
//! data and a width, never a galley.
//!
//! The menu is the clearest example of why the lifetime has to live in the
//! component: a caller that only draws a trigger while its row is hovered
//! destroys the popup as soon as the pointer moves into it. [`menu_is_open`]
//! lets a row keep its controls alive for the popup's lifetime, and the
//! component's stable popup id means the menu reopens exactly once.

pub mod chat;
pub use chat::ChatShell;

pub mod layout;
pub use layout::{Epoch, cached, epoch, observe};

/// A screen or panel that owns its own layout.
///
/// Components still run every frame (immediate mode); they use
/// [`layout::cached`] for any measurement that should survive a still frame,
/// keyed by their content and the layout epoch. A window is a component whose
/// `show` owns its panels, insets and size policy; a button is a component
/// whose `show` owns its label measurement and hit area. Screens compose
/// components rather than reaching into each other's rectangles.
pub trait Screen {
    fn show(&mut self, ui: &mut egui::Ui);
}

pub mod text;
pub use text::Fit;

mod button;
pub use button::{TextButton, band_button, icon_action};

mod alert;
pub use alert::{Alert, AlertResponse, AlertSeverity, AlertVariant};

pub mod containers;
pub use containers::{
    Area, CentralPanel, Panel, Scroll, Window, actions_row, centered_column, centered_row, column,
    row, separator, space, top_row, with_layout, wrapped_row,
};

mod controls;
pub use controls::{
    Button, ComboBox, Image, Label, Select, TextField, Toggle, add, add_enabled, add_sized, button,
    caption, checkbox, focus, label, label_fit, paragraph, selectable_label, spinner,
};

pub mod paint;
pub use paint::{
    advance_cursor_after_rect, allocate_exact_size, allocate_ui_with_layout, allocate_width,
    centered_justified, column_gap, columns, gap, interact, new_child, painter, row_gap, scope,
    scope_builder, scope_id, scroll_style, scroll_to_rect, set_max_width, set_min_height,
    set_min_size, set_min_width, set_width, visuals_mut,
};

mod menu;
pub use menu::{
    any_menu_open, close_menu, menu_button, menu_is_open, menu_item, menu_item_with, open_menu,
};
