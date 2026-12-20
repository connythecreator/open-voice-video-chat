//! The global detail level, persisted next to the theme.

use std::io;
use std::path::{Path, PathBuf};

const DETAIL_FILE: &str = "detail-level";

/// How much detail the whole client shows. The level is global and persisted,
/// and it changes which rows are visible, not their values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum DetailLevel {
    #[default]
    Simple,
    Advanced,
    Expert,
}

impl DetailLevel {
    pub const ALL: [DetailLevel; 3] = [
        DetailLevel::Simple,
        DetailLevel::Advanced,
        DetailLevel::Expert,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            DetailLevel::Simple => "simple",
            DetailLevel::Advanced => "advanced",
            DetailLevel::Expert => "expert",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            DetailLevel::Simple => 0,
            DetailLevel::Advanced => 1,
            DetailLevel::Expert => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            0 => DetailLevel::Simple,
            1 => DetailLevel::Advanced,
            _ => DetailLevel::Expert,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "simple" => Some(DetailLevel::Simple),
            "advanced" => Some(DetailLevel::Advanced),
            "expert" => Some(DetailLevel::Expert),
            _ => None,
        }
    }

    /// The level persists in the shared configuration directory, so both
    /// frontends start in the same level and a restart does not reset it.
    pub fn path() -> Option<PathBuf> {
        ovvc_config::config_dir().map(|dir| dir.join(DETAIL_FILE))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_parse_case_insensitively() {
        assert_eq!(DetailLevel::parse("simple"), Some(DetailLevel::Simple));
        assert_eq!(
            DetailLevel::parse(" ADVANCED "),
            Some(DetailLevel::Advanced)
        );
        assert_eq!(DetailLevel::parse("Expert\n"), Some(DetailLevel::Expert));
        assert_eq!(DetailLevel::parse("verbose"), None);
    }

    #[test]
    fn indexes_round_trip() {
        for level in DetailLevel::ALL {
            assert_eq!(DetailLevel::from_index(level.index()), level);
        }
        assert_eq!(DetailLevel::from_index(99), DetailLevel::Expert);
    }

    #[test]
    fn save_and_load_use_one_plain_text_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DETAIL_FILE);
        DetailLevel::Advanced.save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "advanced\n");
        assert_eq!(DetailLevel::load_from(&path), Some(DetailLevel::Advanced));
    }

    #[test]
    fn a_missing_or_broken_file_keeps_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(DETAIL_FILE);
        assert_eq!(DetailLevel::load_from(&missing), None);

        let broken = dir.path().join("broken");
        std::fs::write(&broken, "loud\n").unwrap();
        assert_eq!(DetailLevel::load_from(&broken), None);
        assert_eq!(DetailLevel::default(), DetailLevel::Simple);
    }
}
