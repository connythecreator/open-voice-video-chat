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

pub mod text;
pub use text::Fit;

mod button;
pub use button::{TextButton, band_button, icon_action, label};

mod menu;
pub use menu::{menu_button, menu_is_open, menu_item, menu_item_with};
