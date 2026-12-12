//! Runtime presentation preferences for the GUI.
//!
//! Text scale, increased contrast and density are stored on the egui context
//! so any custom-painted widget can read them without threading `AppState`
//! through every helper. The values themselves are persisted by
//! `ovvc_frontend::preferences`; this module only applies them to a frame.

use egui::Context;
use ovvc_frontend::{Density, TextScale};

fn text_scale_id() -> egui::Id {
    egui::Id::unique("ovvc.preferences.text_scale")
}

fn contrast_id() -> egui::Id {
    egui::Id::unique("ovvc.preferences.increased_contrast")
}

fn density_id() -> egui::Id {
    egui::Id::unique("ovvc.preferences.density")
}

/// Install all three preferences for the next frame.
///
/// The text scale uses egui's context zoom factor, so the whole window scales
/// together: type, row heights, panels and scroll areas keep their proportions
/// and nothing clips inside a widget.
pub fn install(ctx: &Context, text_scale: TextScale, increased_contrast: bool, density: Density) {
    let factor = text_scale.factor();
    if (ctx.zoom_factor() - factor).abs() > f32::EPSILON {
        ctx.set_zoom_factor(factor);
    }
    ctx.data_mut(|data| {
        data.insert_temp(text_scale_id(), text_scale);
        data.insert_temp(contrast_id(), increased_contrast);
        data.insert_temp(density_id(), density);
    });
}

pub fn text_scale(ctx: &Context) -> TextScale {
    ctx.data(|data| data.get_temp::<TextScale>(text_scale_id()))
        .unwrap_or_default()
}

pub fn increased_contrast(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(contrast_id()))
        .unwrap_or(false)
}

pub fn density(ctx: &Context) -> Density {
    ctx.data(|data| data.get_temp::<Density>(density_id()))
        .unwrap_or_default()
}

/// The current row height in points, from the density preference.
pub fn row_height(ctx: &Context) -> f32 {
    density(ctx).row_height()
}

/// The current row padding in points, from the density preference.
pub fn padding(ctx: &Context) -> f32 {
    density(ctx).padding()
}

/// The vertical gap between stacked dense list rows, in points.
///
/// This is separate from [`row_height`] because message rows and category
/// headers grow with their content rather than a fixed height. `comfortable`
/// keeps the 3px gap the transcript used before density reached these lists,
/// so the default screen does not move; compact tightens it and spacious
/// opens it up.
pub fn row_gap(ctx: &Context) -> f32 {
    match density(ctx) {
        Density::Compact => 2.0,
        Density::Comfortable => 3.0,
        Density::Spacious => 6.0,
    }
}
