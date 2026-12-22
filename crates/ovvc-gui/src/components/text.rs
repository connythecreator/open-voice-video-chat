//! Text layout owned by the component, not the caller.
//!
//! A component knows its own width and height policy, so it lays the label out
//! itself: wrapping when the height may grow, truncating with an ellipsis when
//! the row has a fixed height. Callers pass the string and never measure it.

use std::sync::Arc;

use egui::{Color32, FontId, Galley, Ui};

/// How a component fits its label into the space it owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Grow the line count until the width is respected.
    Wrap,
    /// Keep one line and end it with an ellipsis when it does not fit.
    Truncate,
}

/// Lay out `text` for a component that owns `width` points.
pub fn galley(
    ui: &Ui,
    text: &str,
    font: &FontId,
    color: Color32,
    width: f32,
    fit: Fit,
) -> Arc<Galley> {
    match fit {
        Fit::Wrap => ui
            .painter()
            .layout(text.to_owned(), font.clone(), color, width),
        Fit::Truncate => truncated(ui, text, font, color, width),
    }
}

/// One line, shortened with an ellipsis until it fits `width`.
pub fn truncated(ui: &Ui, text: &str, font: &FontId, color: Color32, width: f32) -> Arc<Galley> {
    let full = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= width {
        return full;
    }
    let mut low = 0usize;
    let mut high = text.chars().count();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let mut candidate: String = text.chars().take(mid).collect();
        candidate.push('…');
        let galley = ui.painter().layout_no_wrap(candidate, font.clone(), color);
        if galley.size().x <= width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut candidate: String = text.chars().take(low).collect();
    if low < text.chars().count() {
        candidate.push('…');
    }
    ui.painter().layout_no_wrap(candidate, font.clone(), color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, FontId, RawInput};

    fn with_ui(test: impl FnMut(&mut egui::Ui)) {
        let ctx = Context::default();
        let mut output = ctx.run_ui(RawInput::default(), test);
        // Headless tests have no painter to apply the font-atlas deltas to.
        output.textures_delta.clear();
    }

    #[test]
    fn a_short_label_is_not_changed() {
        let font = FontId::monospace(12.0);
        with_ui(|ui| {
            let galley = truncated(ui, "reply", &font, egui::Color32::WHITE, 200.0);
            assert_eq!(galley.text(), "reply");
        });
    }

    #[test]
    fn a_long_label_truncates_and_ends_with_an_ellipsis() {
        let font = FontId::monospace(12.0);
        with_ui(|ui| {
            let galley = truncated(
                ui,
                "a label that is far too long for this narrow component",
                &font,
                egui::Color32::WHITE,
                60.0,
            );
            assert!(galley.size().x <= 60.0);
            assert!(galley.text().ends_with('…'));
            assert!(!galley.text().contains("far too long"));
        });
    }

    #[test]
    fn wrapping_respects_the_width_and_can_take_more_than_one_line() {
        let font = FontId::monospace(12.0);
        with_ui(|ui| {
            let galley = galley(
                ui,
                "a label that should wrap across several lines",
                &font,
                egui::Color32::WHITE,
                80.0,
                Fit::Wrap,
            );
            assert!(galley.rows.len() > 1);
            assert!(galley.size().x <= 80.0);
        });
    }
}
