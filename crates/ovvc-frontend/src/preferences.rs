//! Presentation and accessibility preferences persisted next to the detail
//! level and the motion settings.
//!
//! The GUI reads these at startup and writes them when the user changes the
//! settings. The TUI and CLI can read the same files, because the choice must
//! survive whichever frontend last changed it.

use std::io;
use std::path::{Path, PathBuf};

const TEXT_SCALE_FILE: &str = "text-scale";
const CONTRAST_FILE: &str = "increased-contrast";
const DENSITY_FILE: &str = "density";
const STREAMER_FILE: &str = "streamer-mode";

/// Whether streamer mode is on, from the file beside the other preferences.
///
/// Streamer mode hides personal detail (invite addresses, invite codes and the
/// local author id) so a window can be shared on a stream without leaking them.
pub fn load_streamer_mode() -> bool {
    ovvc_config::config_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join(STREAMER_FILE)).ok())
        .map(|text| matches!(text.trim(), "on" | "true" | "yes" | "1"))
        .unwrap_or(false)
}

/// Write the streamer-mode preference. A missing config directory is a no-op,
/// as for the other preferences.
pub fn save_streamer_mode(on: bool) -> io::Result<()> {
    let Some(dir) = ovvc_config::config_dir() else {
        return Ok(());
    };
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(STREAMER_FILE), if on { "on\n" } else { "off\n" })
}

/// The global text scale, as a percentage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TextScale {
    #[default]
    Percent100,
    Percent125,
    Percent150,
    Percent200,
}

impl TextScale {
    pub const ALL: [TextScale; 4] = [
        TextScale::Percent100,
        TextScale::Percent125,
        TextScale::Percent150,
        TextScale::Percent200,
    ];

    pub const fn percent(self) -> u16 {
        match self {
            TextScale::Percent100 => 100,
            TextScale::Percent125 => 125,
            TextScale::Percent150 => 150,
            TextScale::Percent200 => 200,
        }
    }

    /// The multiplier the GUI applies to the whole window.
    pub fn factor(self) -> f32 {
        self.percent() as f32 / 100.0
    }

    pub const fn label(self) -> &'static str {
        match self {
            TextScale::Percent100 => "100%",
            TextScale::Percent125 => "125%",
            TextScale::Percent150 => "150%",
            TextScale::Percent200 => "200%",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            TextScale::Percent100 => 0,
            TextScale::Percent125 => 1,
            TextScale::Percent150 => 2,
            TextScale::Percent200 => 3,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => TextScale::Percent125,
            2 => TextScale::Percent150,
            3 => TextScale::Percent200,
            _ => TextScale::Percent100,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_end_matches('%').trim();
        match text.to_ascii_lowercase().as_str() {
            "" | "100" | "default" | "normal" => Some(TextScale::Percent100),
            "125" => Some(TextScale::Percent125),
            "150" => Some(TextScale::Percent150),
            "200" => Some(TextScale::Percent200),
            _ => None,
        }
    }

    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(TEXT_SCALE_FILE))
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
        std::fs::write(path, format!("{}\n", self.percent()))
    }
}

/// The accessibility increased-contrast preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IncreasedContrast {
    #[default]
    Off,
    On,
}

impl IncreasedContrast {
    pub const ALL: [IncreasedContrast; 2] = [IncreasedContrast::Off, IncreasedContrast::On];

    pub const fn enabled(self) -> bool {
        matches!(self, IncreasedContrast::On)
    }

    pub const fn label(self) -> &'static str {
        match self {
            IncreasedContrast::Off => "off",
            IncreasedContrast::On => "on",
        }
    }

    pub const fn from_bool(on: bool) -> Self {
        if on {
            IncreasedContrast::On
        } else {
            IncreasedContrast::Off
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "yes" => Some(IncreasedContrast::On),
            "off" | "false" | "0" | "no" => Some(IncreasedContrast::Off),
            _ => None,
        }
    }

    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(CONTRAST_FILE))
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

/// How tightly list and settings rows are packed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Density {
    Compact,
    #[default]
    Comfortable,
    Spacious,
}

impl Density {
    pub const ALL: [Density; 3] = [Density::Compact, Density::Comfortable, Density::Spacious];

    pub const fn label(self) -> &'static str {
        match self {
            Density::Compact => "compact",
            Density::Comfortable => "comfortable",
            Density::Spacious => "spacious",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Density::Compact => 0,
            Density::Comfortable => 1,
            Density::Spacious => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            0 => Density::Compact,
            2 => Density::Spacious,
            _ => Density::Comfortable,
        }
    }

    /// Row height in points. Never below the 24px accessibility floor.
    pub const fn row_height(self) -> f32 {
        match self {
            Density::Compact => 24.0,
            Density::Comfortable => 28.0,
            Density::Spacious => 32.0,
        }
    }

    /// Row padding in points.
    pub const fn padding(self) -> f32 {
        match self {
            Density::Compact => 6.0,
            Density::Comfortable => 8.0,
            Density::Spacious => 12.0,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "compact" | "dense" | "tight" => Some(Density::Compact),
            "comfortable" | "default" | "normal" | "" => Some(Density::Comfortable),
            "spacious" | "roomy" | "loose" => Some(Density::Spacious),
            _ => None,
        }
    }

    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(DENSITY_FILE))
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
