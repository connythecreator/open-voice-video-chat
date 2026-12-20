//! Layout and type metrics pinned to the 2026-12-10 design gate.
//!
//! The OpenPencil source (`ovvc-design/Icon.fig`) and
//! `UI-REFINEMENT-GATE-2026-12-10.md` are the source of truth. The GUI reads
//! these constants instead of repeating magic numbers, so a parity fix lands in
//! one place and the headless tests can assert it.

// Main window chrome.
pub const TOP_BAR_H: f32 = 36.0;
pub const TOP_BAR_PAD_X: i8 = 12;
pub const TOP_BAR_PAD_Y: i8 = 6;
pub const SEARCH_H: f32 = 28.0;
/// The search field's width at the design width (frame `737286375:14`).
pub const SEARCH_W: f32 = 280.0;
pub const STATUS_H: f32 = 24.0;

// Named paddings from gate 3.2.
pub const CENTRAL_PAD_X: i8 = 16;
pub const CENTRAL_PAD_Y: i8 = 8;
pub const COMPOSER_PAD_X: i8 = 16;
pub const COMPOSER_PAD_Y: i8 = 8;
pub const FIELD_PAD_X: i8 = 8;
pub const FIELD_PAD_Y: i8 = 4;

/// The message action band. Gate 3.2 fixes its height at 18px; it is painted
/// only on row hover or focus, and its space is always reserved so revealing
/// it never reflows the transcript.
pub const MESSAGE_BAND_H: f32 = 18.0;

// The three columns.
pub const SIDEBAR_W: f32 = 216.0;
pub const SIDEBAR_PAD_X: i8 = 10;
pub const SIDEBAR_PAD_Y: i8 = 8;
pub const MEMBER_W: f32 = 200.0;
pub const MEMBER_COLLAPSED_W: f32 = 32.0;
pub const MEMBER_PAD_X: i8 = 12;
pub const MEMBER_PAD_Y: i8 = 8;
/// The current-user card inside the member rail, 12px padding each side.
pub const MEMBER_CARD_W: f32 = MEMBER_W - 2.0 * MEMBER_PAD_X as f32;
pub const CHANNEL_ROW_H: f32 = 28.0;
/// The transcript width kept when the fixed columns would otherwise crowd it.
/// At a 760x480 window and 200% text scale the logical viewport is 380px, so
/// the 216px sidebar plus the 200px member rail would leave only 1px of chat.
pub const MIN_CENTRAL_W: f32 = 240.0;

// The minimum interaction target. Gate 3.2: at least 28 by 24, 24px floor.
pub const INTERACT_W: f32 = 28.0;
pub const INTERACT_H: f32 = 24.0;

// Settings page (gate 3.9).
pub const SETTINGS_PAD_X: i8 = 24;
pub const SETTINGS_PAD_TOP: i8 = 24;
pub const SETTINGS_PAD_BOTTOM: i8 = 32;
pub const SETTINGS_CONTENT_MAX: f32 = 1160.0;
pub const SETTINGS_RAIL_MIN: f32 = 240.0;
pub const SETTINGS_RAIL_MAX: f32 = 300.0;
/// The left settings nav. It keeps the design's 210-240px band at normal
/// window sizes and narrows on small windows instead of eating the changer.
pub const SETTINGS_NAV_MIN: f32 = 96.0;
pub const SETTINGS_NAV_MAX: f32 = 240.0;
/// The gutter between setting columns. Whole section groups move between
/// columns; a label never separates from its control.
pub const SETTINGS_COLUMN_GAP: f32 = 24.0;
/// A second column appears at this workspace width, a third at the higher one.
pub const SETTINGS_COLUMNS_2: f32 = 1050.0;
pub const SETTINGS_COLUMNS_3: f32 = 1500.0;
/// The 16px row gap is split 8 before the hairline and 8 after it.
pub const SETTINGS_ROW_GAP_HALF: f32 = 8.0;
pub const SETTINGS_NAME_DESC_GAP: f32 = 8.0;
pub const SETTINGS_HEADING_GAP: f32 = 8.0;
/// The vertical rule between the list and the contextual rail. It is derived
/// from `border` at this factor so it separates without becoming a focal
/// point.
pub const SETTINGS_DIVIDER_DIM: f32 = 0.45;
/// The narrowest labelled option button, before the label is measured.
pub const SETTINGS_OPTION_MIN_W: f32 = 28.0;

// The closed type scale (gate 3.1), one token per step. Every literal size in
// the GUI reads one of these or a role below, so the acceptance grep stays
// empty and the scale cannot drift.
// The 2026-12-19 scale: body text never drops below 12px and a setting or
// dialog label never below 14px. The earlier 10/11/13 steps were retired
// because they were the readability floor, not a hierarchy.
pub const TYPE_MICRO: f32 = 12.0;
pub const TYPE_SMALL: f32 = 12.0;
pub const TYPE_LABEL: f32 = 12.0;
pub const TYPE_READ: f32 = 14.0;
pub const TYPE_BODY_READ: f32 = 14.0;
pub const TYPE_HEADING: f32 = 16.0;
pub const TYPE_DISPLAY: f32 = 22.0;
pub const TYPE_DISPLAY_LARGE: f32 = 26.0;

// Settings type scale.
pub const SETTINGS_PAGE_HEADING: f32 = 22.0;
pub const SETTINGS_SECTION_HEADING: f32 = 16.0;
pub const SETTINGS_NAME: f32 = 14.0;
pub const SETTINGS_DESC: f32 = 12.0;
pub const SETTINGS_RAIL_HEADING: f32 = 14.0;
pub const SETTINGS_RAIL_LABEL: f32 = 12.0;
pub const SETTINGS_KEYBOARD: f32 = 12.0;
pub const SETTINGS_METADATA: f32 = 12.0;

// The detail slider.
pub const SLIDER_TRACK: f32 = 2.0;
pub const SLIDER_ACTIVE: f32 = 8.0;
pub const SLIDER_FOCUS: f32 = 2.0;
pub const SLIDER_LABEL: f32 = 12.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn the_layout_metrics_match_the_gate() {
        assert_eq!(TOP_BAR_H, 36.0);
        assert_eq!(SEARCH_H, 28.0);
        assert_eq!(STATUS_H, 24.0);
        assert_eq!(SIDEBAR_W, 216.0);
        assert_eq!(MEMBER_W, 200.0);
        assert!(
            CHANNEL_ROW_H >= 24.0,
            "channel rows must meet the 24px floor"
        );
        assert!(
            INTERACT_H >= 24.0,
            "interaction targets meet the 24px floor"
        );
        assert!(INTERACT_W >= 24.0);
        assert_eq!(SETTINGS_PAGE_HEADING, 22.0);
        assert_eq!(SETTINGS_SECTION_HEADING, 16.0);
        assert_eq!(SETTINGS_NAME, 14.0);
        assert_eq!(SETTINGS_DESC, 12.0);
        assert!(
            SETTINGS_RAIL_MIN >= 240.0 && SETTINGS_RAIL_MAX <= 300.0,
            "the settings rail stays in 240..=300"
        );
        assert!(
            SETTINGS_CONTENT_MAX >= 1160.0,
            "the settings content keeps the expansive left-biased width"
        );
        assert!(
            SETTINGS_NAV_MIN >= 96.0 && SETTINGS_NAV_MAX <= 240.0,
            "the settings nav narrows on small windows and caps at 240"
        );
        assert!(SETTINGS_COLUMN_GAP >= 20.0 && SETTINGS_COLUMN_GAP <= 24.0);
        assert!(SETTINGS_COLUMNS_2 < SETTINGS_COLUMNS_3);
        assert_eq!(MEMBER_CARD_W, 176.0);
        assert_eq!(SEARCH_W, 280.0);
        assert_eq!(
            (CENTRAL_PAD_X, CENTRAL_PAD_Y, COMPOSER_PAD_X, COMPOSER_PAD_Y),
            (16, 8, 16, 8)
        );
        assert_eq!((FIELD_PAD_X, FIELD_PAD_Y), (8, 4));
        assert_eq!(MESSAGE_BAND_H, 18.0);
    }

    #[test]
    fn the_type_scale_is_the_gate_scale() {
        let scale = [
            TYPE_MICRO,
            TYPE_SMALL,
            TYPE_LABEL,
            TYPE_READ,
            TYPE_BODY_READ,
            TYPE_HEADING,
            TYPE_DISPLAY,
            TYPE_DISPLAY_LARGE,
        ];
        assert_eq!(scale, [12.0, 12.0, 12.0, 14.0, 14.0, 16.0, 22.0, 26.0]);
        assert!(!scale.contains(&9.0), "9px is banned by gate 3.1");
        assert!(!scale.contains(&10.0), "10px is below the body floor");
        assert!(!scale.contains(&11.0), "11px is below the body floor");
        assert!(!scale.contains(&15.0), "15px is off the gate scale");
        assert!(!scale.contains(&18.0), "18px is off the gate scale");
        assert!(
            scale.iter().all(|size| *size >= 12.0),
            "body text is never below 12px"
        );
        assert!(!scale.contains(&24.0), "24px is off the gate scale");
    }
}
