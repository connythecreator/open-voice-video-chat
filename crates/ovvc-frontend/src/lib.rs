//! Presentation logic shared by the GUI, the terminal UI and the CLI.
//!
//! This crate has no window-toolkit or terminal dependency. It owns the
//! choices that must read the same in every frontend: the persisted detail
//! level, presence words and glyphs, the small text formatters, the policy
//! axis table and the voice-call labels. Rendering and event handling stay in
//! the frontends.

pub mod detail;
pub mod errors;
pub mod format;
pub mod motion;
pub mod policy;
pub mod preferences;
pub mod presence;
pub mod setup;
pub mod voice;

pub use detail::DetailLevel;
pub use errors::{ERROR_CODES, ErrorCode, by_id as error_code_by_id, lookup as error_code_for};
pub use format::{elide, format_date, format_minute, human_size, parse_minute, reaction_label};
pub use motion::{MotionLevel, ReducedMotion};
pub use policy::{PolicyAxisRow, policy_axis_rows};
pub use preferences::{
    Density, IncreasedContrast, TextScale, load_streamer_mode, save_streamer_mode,
};
pub use presence::Presence;
pub use voice::{
    VOICE_CAPACITY, append_marker, media_label, member_markers, role_markers, topology_label,
};
