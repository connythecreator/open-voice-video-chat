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
pub const STATUS_H: f32 = 24.0;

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
pub const SETTINGS_CONTENT_MAX: f32 = 720.0;
pub const SETTINGS_RAIL_MIN: f32 = 340.0;
pub const SETTINGS_RAIL_MAX: f32 = 360.0;
/// The 12px row gap is split 6 before the hairline and 6 after it.
pub const SETTINGS_ROW_GAP_HALF: f32 = 6.0;
pub const SETTINGS_NAME_DESC_GAP: f32 = 4.0;
pub const SETTINGS_HEADING_GAP: f32 = 8.0;

// Settings type scale.
pub const SETTINGS_PAGE_HEADING: f32 = 22.0;
pub const SETTINGS_SECTION_HEADING: f32 = 16.0;
pub const SETTINGS_NAME: f32 = 14.5;
pub const SETTINGS_DESC: f32 = 12.0;
pub const SETTINGS_RAIL_HEADING: f32 = 14.5;
pub const SETTINGS_RAIL_LABEL: f32 = 11.0;
pub const SETTINGS_KEYBOARD: f32 = 11.0;
pub const SETTINGS_METADATA: f32 = 10.0;

// The detail slider.
pub const SLIDER_TRACK: f32 = 2.0;
pub const SLIDER_ACTIVE: f32 = 8.0;
pub const SLIDER_FOCUS: f32 = 2.0;
pub const SLIDER_LABEL: f32 = 11.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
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
        assert_eq!(SETTINGS_NAME, 14.5);
        assert_eq!(SETTINGS_DESC, 12.0);
        assert!(
            SETTINGS_RAIL_MIN >= 340.0 && SETTINGS_RAIL_MAX <= 360.0,
            "the settings rail stays in 340..=360"
        );
        assert_eq!(MEMBER_CARD_W, 176.0);
    }
}
