//! The theme-mapped loading grid, now shared through `ovvc-egui-widgets`.
//!
//! The implementation and its tests live in the widgets crate; this module
//! only re-exports them so existing `crate::loading::spinner` call sites keep
//! working.

pub use ovvc_egui_widgets::loading::*;
