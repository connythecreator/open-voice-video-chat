//! Shared egui terminal widgets for the ovvc frontends.
//!
//! The GUI and any other egui frontend draw from the same phosphor palette and
//! the same square, flat controls here, so the terminal look stays consistent
//! across frontends without each one copying the drawing code.

pub mod loading;
pub mod theme;
pub mod widgets;

pub use theme::{Palette, install, install_with, palette};
pub use widgets::{
    StageTone, Tone, bordered_button, bracket_button, field_frame, log_pane, log_row, panel_frame,
    primary_button, row_divider, rule, separator, stage_row, window_strip,
};
