//! Composable UI assemblies.
//!
//! `widgets` paints the primitives (icon buttons, framed fields, rules).
//! This module is the layer above it: small, reusable components that own
//! their behaviour and their layout.
//!
//! The rule is that a component owns the parts a screen should not have to
//! repeat: text measurement and wrapping ([`text`]), button label policy
//! ([`TextButton`]), the lifetime of a menu popup ([`menu`]), and the size of a
//! row. A screen passes data and a width, never a galley.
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
pub use button::{TextButton, band_button, icon_action, label};

mod menu;
pub use menu::{menu_button, menu_is_open, menu_item, menu_item_with};
