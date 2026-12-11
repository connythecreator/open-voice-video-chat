//! Custom guild emoji and stickers.
//!
//! A custom emoji is guild metadata, not a message: one signed
//! [`crate::EventKind::CustomEmojiCreated`] event names it, and the image is an
//! ordinary content-addressed blob in the same store as attachments, so it
//! inherits the attachment hash and size checks. Names live in a guild shard
//! keyed by the name itself and converge with the same `(lamport, event_id)`
//! rule every other metadata row uses.

use serde::{Deserialize, Serialize};

use crate::attachment::AttachmentId;
use crate::error::{CoreError, Result};
use crate::model::{EmojiKind, EventId, GuildId};

/// Shortest accepted custom-emoji name.
pub const MIN_EMOJI_NAME_LEN: usize = 2;
/// Longest accepted custom-emoji name.
pub const MAX_EMOJI_NAME_LEN: usize = 32;

/// Names a guild may not claim.
///
/// `everyone` and `here` are mention words, so an emoji with either name would
/// make `:everyone:` ambiguous with a mention parser later. The rest are
/// reserved for the protocol and moderation surfaces this release documents.
pub const RESERVED_EMOJI_NAMES: &[&str] =
    &["everyone", "here", "system", "admin", "moderator", "ovvc"];

/// Stable refusal for a name a guild already has.
pub const EMOJI_NAME_TAKEN: &str = "emoji name already in use";
/// Stable refusal for deleting a name the guild does not have.
pub const EMOJI_NOT_FOUND: &str = "emoji not found";

/// Whether `name` is a syntactically valid custom-emoji name.
///
/// Valid names are 2 to 32 characters of lowercase ASCII letters, digits and
/// underscores. The rule is the same on the local write path and on import, so
/// a peer cannot store a name a local author could not have written.
pub fn is_valid_emoji_name(name: &str) -> bool {
    (MIN_EMOJI_NAME_LEN..=MAX_EMOJI_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Whether `name` is one of the [`RESERVED_EMOJI_NAMES`].
pub fn is_reserved_emoji_name(name: &str) -> bool {
    RESERVED_EMOJI_NAMES.contains(&name)
}

/// Validate a custom-emoji name, returning a stable error for every refusal.
pub fn validate_emoji_name(name: &str) -> Result<()> {
    let length = name.len();
    if !(MIN_EMOJI_NAME_LEN..=MAX_EMOJI_NAME_LEN).contains(&length) {
        return Err(CoreError::InvalidInput(format!(
            "emoji name must be {MIN_EMOJI_NAME_LEN} to {MAX_EMOJI_NAME_LEN} characters"
        )));
    }
    if !is_valid_emoji_name(name) {
        return Err(CoreError::InvalidInput(
            "emoji name may only use lowercase letters, digits and underscore".to_string(),
        ));
    }
    if is_reserved_emoji_name(name) {
        return Err(CoreError::InvalidInput(format!(
            "emoji name is reserved: {name}"
        )));
    }
    Ok(())
}

/// One live custom emoji resolved from a guild's event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomEmoji {
    pub guild_id: GuildId,
    pub name: String,
    pub image: AttachmentId,
    pub animated: bool,
    pub kind: EmojiKind,
    /// The `(lamport, event_id)` position that created the winning row.
    pub lamport: u64,
    pub event_id: EventId,
}

/// One durable custom-emoji write requested of a daemon.
///
/// A frontend sends this over IPC; the daemon maps it to the signed event the
/// log carries, signs it as the local identity and appends it through the same
/// local gate an imported event passes. A refused write returns the gate's
/// error and writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EmojiWrite {
    /// Create an emoji and return the signed `CustomEmojiCreated` event.
    Create {
        name: String,
        image: AttachmentId,
        animated: bool,
        kind: EmojiKind,
    },
    /// Tombstone an emoji and return the signed `CustomEmojiDeleted` event.
    Delete { name: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_name_table() {
        // Allowed.
        for name in ["ok", "party_parrot", "a1", "x_y_z"] {
            assert!(validate_emoji_name(name).is_ok(), "{name}");
        }
        let longest = "a".repeat(MAX_EMOJI_NAME_LEN);
        assert!(validate_emoji_name(&longest).is_ok());

        // Too short, too long.
        assert!(validate_emoji_name("a").is_err());
        let too_long = "a".repeat(MAX_EMOJI_NAME_LEN + 1);
        assert!(validate_emoji_name(&too_long).is_err());

        // Uppercase and punctuation.
        assert!(validate_emoji_name("Party").is_err());
        assert!(validate_emoji_name("par-ty").is_err());
        assert!(validate_emoji_name("par ty").is_err());
        assert!(validate_emoji_name("émoji").is_err());

        // Reserved.
        assert!(validate_emoji_name("everyone").is_err());
        assert!(validate_emoji_name("here").is_err());
        assert!(validate_emoji_name("system").is_err());
    }

    #[test]
    fn the_length_bound_is_inclusive_and_excludes_one_character_names() {
        assert!(validate_emoji_name("ab").is_ok());
        assert!(validate_emoji_name("a").is_err());
        assert!(validate_emoji_name(&"a".repeat(MAX_EMOJI_NAME_LEN)).is_ok());
        assert!(validate_emoji_name(&"a".repeat(MAX_EMOJI_NAME_LEN + 1)).is_err());
    }
}
