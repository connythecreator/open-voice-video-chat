//! Local social preferences: friend settings and the block list.
//!
//! Relationships themselves are recoverable from signed guild events; only the
//! things that are deliberately local live here. The file is
//! `config_dir()/social.json` and has the shape
//! `{ "settings": { ... }, "blocked": [ ... ] }`. It contains no secret: an
//! author id is a public key, and the block list is a local preference.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use ovvc_core::{AuthorId, SocialSettings};

use crate::error::{ConfigError, Result};
use crate::load::config_dir;

/// The serialized file shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SocialFile {
    settings: SocialSettings,
    blocked: Vec<AuthorId>,
}

/// The persisted social preferences.
///
/// A store without a path is an in-memory fallback: reads work, writes are a
/// no-op. That is what a process does when the platform has no configuration
/// directory, and it keeps every caller from having to branch on the answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocialStore {
    settings: SocialSettings,
    blocked: BTreeSet<AuthorId>,
    path: Option<PathBuf>,
}

impl SocialStore {
    /// Load the per-user file, or an in-memory store when there is no config
    /// directory.
    ///
    /// A missing or malformed file falls back to the defaults rather than
    /// stopping the daemon. A malformed file is not rewritten until a setting
    /// changes, so a user can still repair it by hand.
    pub fn load() -> Self {
        match config_dir() {
            Some(dir) => Self::load_from(dir.join("social.json")),
            None => Self::in_memory(),
        }
    }

    /// Load from an explicit path. Used by tests and portable installs.
    pub fn load_from(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut store = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(file) = serde_json::from_str::<SocialFile>(&text)
        {
            store.settings = file.settings;
            store.blocked = file.blocked.into_iter().collect();
        }
        store
    }

    /// A store that never touches disk.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The file this store reads and writes, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn settings(&self) -> &SocialSettings {
        &self.settings
    }

    /// The blocked authors in sorted order.
    pub fn blocked(&self) -> Vec<AuthorId> {
        self.blocked.iter().copied().collect()
    }

    pub fn is_blocked(&self, author: AuthorId) -> bool {
        self.blocked.contains(&author)
    }

    /// Replace the privacy settings and persist them.
    pub fn set_settings(&mut self, settings: SocialSettings) -> Result<()> {
        settings
            .validate()
            .map_err(|error| ConfigError::Invalid(error.to_string()))?;
        let previous = self.settings.clone();
        self.settings = settings;
        if let Err(error) = self.save() {
            self.settings = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Add `author` to the local block list and persist it.
    pub fn block(&mut self, author: AuthorId) -> Result<()> {
        if !self.blocked.insert(author) {
            return Ok(());
        }
        if let Err(error) = self.save() {
            self.blocked.remove(&author);
            return Err(error);
        }
        Ok(())
    }

    /// Remove `author` from the local block list and persist it.
    pub fn unblock(&mut self, author: AuthorId) -> Result<()> {
        if !self.blocked.remove(&author) {
            return Ok(());
        }
        if let Err(error) = self.save() {
            self.blocked.insert(author);
            return Err(error);
        }
        Ok(())
    }

    /// Write the current state, atomically.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let file = SocialFile {
            settings: self.settings.clone(),
            blocked: self.blocked.iter().copied().collect(),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|error| ConfigError::Serialize(error.to_string()))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text.as_bytes()).map_err(|source| ConfigError::Io {
            path: temporary.clone(),
            source,
        })?;
        fs::rename(&temporary, path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::{PresencePolicy, RequestPolicy};

    #[test]
    fn defaults_are_private_and_the_file_round_trips() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("social.json");
        let mut store = SocialStore::load_from(&path);
        assert_eq!(store.settings(), &SocialSettings::default());
        assert!(store.blocked().is_empty());

        let settings = SocialSettings {
            allow_non_friend_dms: true,
            requests: RequestPolicy::FriendsOfFriends,
            presence: PresencePolicy::Nobody,
        };
        store.set_settings(settings.clone()).expect("save settings");
        let blocked = AuthorId([7u8; 32]);
        store.block(blocked).expect("save block");
        assert!(store.is_blocked(blocked));

        let loaded = SocialStore::load_from(&path);
        assert_eq!(loaded.settings(), &settings);
        assert_eq!(loaded.blocked(), vec![blocked]);
        assert!(loaded.is_blocked(blocked));
    }

    #[test]
    fn an_in_memory_store_keeps_reads_and_ignores_writes() {
        let mut store = SocialStore::in_memory();
        assert!(store.save().is_ok());
        let author = AuthorId([9u8; 32]);
        store.block(author).expect("in-memory block");
        assert!(store.is_blocked(author));
        store.unblock(author).expect("in-memory unblock");
        assert!(!store.is_blocked(author));
        assert!(store.path().is_none());
    }

    #[test]
    fn a_malformed_file_falls_back_to_defaults() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("social.json");
        fs::write(&path, b"not json").expect("write garbage");
        let store = SocialStore::load_from(&path);
        assert_eq!(store.settings(), &SocialSettings::default());
        assert!(store.blocked().is_empty());
    }
}
