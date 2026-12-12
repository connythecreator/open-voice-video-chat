//! Animation preferences, persisted next to the detail level and the theme.
//!
//! The GUI reads these at startup and writes them when the user changes the
//! settings. The TUI and CLI do not render motion, but they can read the same
//! files so a future terminal effect uses the same choice.

use std::io;
use std::path::{Path, PathBuf};

const MOTION_FILE: &str = "motion-level";
const REDUCED_FILE: &str = "reduced-motion";

/// How much animation the window runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum MotionLevel {
    /// No transitions; the loader is static. The same motion as reduced motion.
    Minimal,
    /// The default, purposeful motion budget.
    #[default]
    Default,
    /// Longer, more visible transitions and a denser activity pulse.
    Ridiculous,
}

impl MotionLevel {
    pub const ALL: [MotionLevel; 3] = [
        MotionLevel::Minimal,
        MotionLevel::Default,
        MotionLevel::Ridiculous,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            MotionLevel::Minimal => "minimal",
            MotionLevel::Default => "default",
            MotionLevel::Ridiculous => "ridiculous",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            MotionLevel::Minimal => 0,
            MotionLevel::Default => 1,
            MotionLevel::Ridiculous => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            0 => MotionLevel::Minimal,
            2 => MotionLevel::Ridiculous,
            _ => MotionLevel::Default,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "minimal" | "min" | "none" => Some(MotionLevel::Minimal),
            "default" | "normal" | "" => Some(MotionLevel::Default),
            "ridiculous" | "max" | "maximal" => Some(MotionLevel::Ridiculous),
            _ => None,
        }
    }

    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(MOTION_FILE))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|path| Self::load_from(&path))
            .unwrap_or_default()
    }

    /// Read a level from `path`, returning `None` when the file is missing or
    /// unreadable. A malformed value keeps the default.
    pub fn load_from(path: &Path) -> Option<Self> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| Self::parse(&text))
    }

    pub fn save(self) -> io::Result<()> {
        let Some(path) = Self::path() else {
            return Ok(());
        };
        self.save_to(&path)
    }

    pub fn save_to(self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, format!("{}\n", self.label()))
    }
}

/// The accessibility reduced-motion preference.
///
/// This is separate from [`MotionLevel`]: reduced motion is an accessibility
/// choice and overrides the level, while the level is a taste choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReducedMotion {
    #[default]
    Off,
    On,
}

impl ReducedMotion {
    pub const ALL: [ReducedMotion; 2] = [ReducedMotion::Off, ReducedMotion::On];

    pub const fn enabled(self) -> bool {
        matches!(self, ReducedMotion::On)
    }

    pub const fn label(self) -> &'static str {
        match self {
            ReducedMotion::Off => "off",
            ReducedMotion::On => "on",
        }
    }

    pub const fn from_bool(on: bool) -> Self {
        if on {
            ReducedMotion::On
        } else {
            ReducedMotion::Off
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => Some(ReducedMotion::On),
            "off" | "false" | "0" | "no" => Some(ReducedMotion::Off),
            _ => None,
        }
    }

    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(REDUCED_FILE))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|path| Self::load_from(&path))
            .unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| Self::parse(&text))
    }

    pub fn save(self) -> io::Result<()> {
        let Some(path) = Self::path() else {
            return Ok(());
        };
        self.save_to(&path)
    }

    pub fn save_to(self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, format!("{}\n", self.label()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_names_parse_and_round_trip() {
        for level in MotionLevel::ALL {
            assert_eq!(MotionLevel::parse(level.label()), Some(level));
            assert_eq!(MotionLevel::from_index(level.index()), level);
        }
        assert_eq!(MotionLevel::from_index(99), MotionLevel::Default);
        assert_eq!(MotionLevel::parse("max"), Some(MotionLevel::Ridiculous));
        assert_eq!(MotionLevel::parse("wobble"), None);
    }

    #[test]
    fn reduced_motion_parses_both_spellings() {
        for value in ["on", "true", "1", "yes", " ON "] {
            assert_eq!(ReducedMotion::parse(value), Some(ReducedMotion::On));
        }
        for value in ["off", "false", "0", "no"] {
            assert_eq!(ReducedMotion::parse(value), Some(ReducedMotion::Off));
        }
        assert_eq!(ReducedMotion::parse("maybe"), None);
        assert_eq!(ReducedMotion::from_bool(true), ReducedMotion::On);
        assert!(ReducedMotion::On.enabled());
        assert!(!ReducedMotion::Off.enabled());
    }

    #[test]
    fn motion_levels_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MOTION_FILE);
        MotionLevel::Ridiculous.save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ridiculous\n");
        assert_eq!(MotionLevel::load_from(&path), Some(MotionLevel::Ridiculous));
    }

    #[test]
    fn reduced_motion_saves_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REDUCED_FILE);
        ReducedMotion::On.save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "on\n");
        assert_eq!(ReducedMotion::load_from(&path), Some(ReducedMotion::On));
    }

    #[test]
    fn missing_or_broken_files_keep_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(MOTION_FILE);
        assert_eq!(MotionLevel::load_from(&missing), None);
        let broken = dir.path().join("broken");
        std::fs::write(&broken, "wobble\n").unwrap();
        assert_eq!(MotionLevel::load_from(&broken), None);
        assert_eq!(MotionLevel::default(), MotionLevel::Default);
        assert_eq!(ReducedMotion::default(), ReducedMotion::Off);
    }
}
