use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::attachment::{Attachment, AttachmentId};
use crate::error::{CoreError, Result};
use crate::invite::Invite;
use crate::signature::{
    HybridKeypair, HybridSignature, SignaturePart, SignatureScheme, sign_hybrid,
    verify_ml_dsa65_encoded,
};

pub const EVENT_VERSION: u8 = 2;
/// Events written before the tagged-kind envelope existed. They remain
/// readable and verifiable forever; only new writes use [`EVENT_VERSION`].
pub const LEGACY_EVENT_VERSION: u8 = 1;

/// Reserved version-2 kind tag for the `RosterAdopted` marker.
///
/// The marker freezes the roster a guild had when it upgraded to proof-backed
/// admission, so members who joined under the old model stay admitted. The
/// store writes it as [`EventKind::Unknown`] today: a peer that predates the
/// marker stores and forwards it without applying it, which is exactly the
/// compatibility rule every newer kind follows. A later release claims this
/// tag for a real variant; until then the tag number belongs to no other kind.
pub const ROSTER_ADOPTED_KIND_TAG: u32 = 20;

/// Reserved version-2 kind tag for `MemberJoinedV2`.
///
/// Tags 0-19 are the pre-admission set, 20 is the `RosterAdopted` marker, and
/// the roles/permissions kinds claim 33-44 (Appendix A proposed 20-31, which
/// would have collided with the marker and this tag). Admission takes 32 so
/// the lanes never have to renumber a shipped tag. A peer that predates this
/// kind stores it as [`EventKind::Unknown`] and forwards it untouched, which
/// is the compatibility rule every newer kind follows.
pub const MEMBER_JOINED_V2_KIND_TAG: u32 = 32;

/// Whether this binary can decode and verify events of `version`.
///
/// Version 1 stores its `EventKind` as a positional postcard enum, so a kind
/// this binary does not know makes the whole body undecodable. Version 2 moves
/// the kind into a `(tag, payload)` pair: an unknown tag is preserved verbatim
/// and simply not applied, which is what lets newer peers add event kinds
/// without making older ones unable to open their own log.
pub const fn supported_event_version(version: u8) -> bool {
    matches!(version, LEGACY_EVENT_VERSION | EVENT_VERSION)
}
/// Domain separator for event signatures.
///
/// The suffix is frozen at `v1` independently of [`EVENT_VERSION`]. A new
/// event version changes the body encoding; changing this string as well
/// would invalidate every signature already written to a log, so the domain
/// stays where it is and only the body under it changes.
const EVENT_SIGNING_DOMAIN: &[u8] = b"ovvc/event/v1\0";

/// Domain for the hybrid event signature.
///
/// A hybrid signature covers the body **and** the author's ML-DSA-65 verifying
/// key, so it uses its own domain rather than the frozen Ed25519 one. The
/// legacy 64-byte shape keeps [`EVENT_SIGNING_DOMAIN`], which is what lets an
/// old event keep verifying byte-for-byte.
const EVENT_HYBRID_SIGNING_DOMAIN: &[u8] = b"ovvc/event/v1-hybrid\0";

/// Separator before the carried ML-DSA-65 key in the hybrid signing message.
///
/// The key is fixed-length, but the separator keeps the body and the key from
/// ever being read as one field if the encoding changes.
const EVENT_PQ_KEY_DOMAIN: &[u8] = b"ovvc/event/v1-hybrid-key\0";

/// Length of a legacy (Ed25519-only) event signature.
pub const LEGACY_SIGNATURE_BYTES: usize = crate::signature::ED25519_SIGNATURE_BYTES;

/// Largest accepted event signature.
///
/// The hybrid envelope is three parts: Ed25519 (64), ML-DSA-65 (3309) and the
/// ML-DSA-65 verifying key (1952), for 5336 bytes with headers. The cap leaves
/// room for an additive part while bounding what a peer can make the process
/// decode and allocate.
pub const MAX_EVENT_SIGNATURE_BYTES: usize = 8 * 1024;

/// Decode a postcard value only if `bytes` is exactly the encoding this crate
/// would emit. `postcard::from_bytes` accepts trailing bytes and overlong
/// varints, which makes the same logical value have many wire spellings; at a
/// trust boundary that turns raw bytes into an unreliable identity key.
pub fn decode_canonical<T>(bytes: &[u8]) -> Result<T>
where
    T: DeserializeOwned + Serialize,
{
    let value: T = postcard::from_bytes(bytes)?;
    let canonical = postcard::to_allocvec(&value)?;
    if canonical.as_slice() != bytes {
        return Err(CoreError::InvalidInput(
            "non-canonical encoding".to_string(),
        ));
    }
    Ok(value)
}

macro_rules! id_type {
    ($name:ident, $len:expr) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            pub fn to_hex(&self) -> String {
                hex::encode(self.0)
            }

            pub fn short(&self) -> String {
                self.to_hex()[..8].to_string()
            }

            pub fn from_slice(bytes: &[u8]) -> Result<Self> {
                if bytes.len() != $len {
                    return Err(CoreError::InvalidId(format!(
                        "expected {} bytes, got {}",
                        $len,
                        bytes.len()
                    )));
                }
                let mut out = [0u8; $len];
                out.copy_from_slice(bytes);
                Ok(Self(out))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&self.to_hex())
                    .finish()
            }
        }

        impl FromStr for $name {
            type Err = CoreError;

            fn from_str(s: &str) -> Result<Self> {
                let s = s.trim();
                let bytes = hex::decode(s)
                    .map_err(|_| CoreError::InvalidId(format!("invalid hex id: {s}")))?;
                Self::from_slice(&bytes)
            }
        }
    };
}

pub(crate) use id_type;

id_type!(GuildId, 32);
id_type!(ChannelId, 16);
id_type!(RoleId, 16);
id_type!(EventId, 32);
id_type!(AuthorId, 32);

/// Verify a detached ed25519 signature made by `public_key`.
///
/// The length check is explicit because ed25519 signatures are always 64
/// bytes; a malformed length is a rejected signature rather than a parse
/// failure. Everything else follows the same path for events and invites.
pub(crate) fn verify_signature(
    public_key: &[u8; 32],
    message: &[u8],
    signature: &[u8],
) -> Result<()> {
    if signature.len() != 64 {
        return Err(CoreError::InvalidSignature);
    }
    let signature = Signature::from_slice(signature)?;
    let key = VerifyingKey::from_bytes(public_key)?;
    key.verify_strict(message, &signature)
        .map_err(|_| CoreError::InvalidSignature)
}

/// Domain separator for the deterministic direct-message guild id.
///
/// # Confidentiality limit
///
/// The id is derived from two public keys, so anyone who knows both authors
/// (or guesses them) can compute the same id, start a node for that guild id
/// and, because guild membership is currently an open event log rather than a
/// keyed capability, sync the DM log. The roadmap's Phase 5 guild key closes
/// this: the id will name the conversation, while access will require a key
/// the two people exchange. Until then a DM is private only in the sense that
/// its guild id is not published in the shared guild's metadata.
const DM_GUILD_DOMAIN: &[u8] = b"ovvc/direct-guild/v1\0";

/// The deterministic guild id for a direct conversation between `a` and `b`.
///
/// Both sides must derive the same id from the same pair, so the keys are
/// sorted before hashing; the argument order therefore never matters. A
/// different pair produces a different id with overwhelming probability.
///
/// See [`DM_GUILD_DOMAIN`] for the confidentiality limits of a derivable id.
pub fn direct_guild_id(a: &AuthorId, b: &AuthorId) -> GuildId {
    let (first, second) = if a.as_bytes() <= b.as_bytes() {
        (a.as_bytes(), b.as_bytes())
    } else {
        (b.as_bytes(), a.as_bytes())
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(DM_GUILD_DOMAIN);
    hasher.update(first);
    hasher.update(second);
    GuildId(*hasher.finalize().as_bytes())
}

impl AuthorId {
    /// Verify a detached ed25519 signature made by this identity.
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        verify_signature(&self.0, message, signature).is_ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    GuildCreated {
        name: String,
    },
    ChannelCreated {
        name: String,
    },
    MemberJoined {
        display_name: String,
    },
    Message {
        body: String,
    },
    // New variants are appended, never inserted: postcard encodes an enum by
    // its variant index, so existing indexes must stay stable.
    MemberRenamed {
        display_name: String,
    },
    MemberLeft,
    /// Replaces the body of the `Message` identified by `target`.
    ///
    /// Only the message's author may edit it. Renderers apply the newest
    /// authorized edit; the original event stays in the log untouched.
    MessageEdited {
        target: EventId,
        body: String,
    },
    /// Tombstones the `Message` identified by `target`. Only its author may
    /// delete it. The body remains in the log on peers that already hold it;
    /// deletion is a rendering instruction, not a cryptographic erasure.
    MessageDeleted {
        target: EventId,
    },
    /// A kind this binary does not understand.
    ///
    /// Version-2 events carry the kind as a `(tag, payload)` pair. When the tag
    /// is unknown, the payload is kept byte-for-byte so the event still
    /// verifies and re-encodes identically. Indexing stores it, renderers
    /// ignore it, and a newer binary that knows `tag` applies it.
    Unknown {
        tag: u32,
        payload: Vec<u8>,
    },
    /// A message that replies to another message and/or mentions members.
    ///
    /// Kept separate from [`EventKind::Message`] so a peer that predates
    /// replies still renders ordinary messages: an older binary treats this
    /// kind as `Unknown` and drops it, rather than misreading a plain message
    /// as one with a reply header. `reply_to` names the event being answered;
    /// `mentions` stores roster [`AuthorId`]s, never display-name strings, so a
    /// rename cannot redirect a past mention.
    MessageV2 {
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
    },
    /// Adds one author's reaction to a message.
    ///
    /// Reactions are events like any other, so every peer converges on the
    /// same set without a separate mutable table, and an offline peer receives
    /// the full reaction history when it next syncs.
    ReactionAdded {
        target: EventId,
        emoji: String,
    },
    /// Removes one author's own reaction from a message.
    ReactionRemoved {
        target: EventId,
        emoji: String,
    },
    /// Records that this identity has read a channel up to an event.
    ///
    /// The marker is a signed event so read state follows the identity across
    /// devices. It carries the channel in the event envelope and the position
    /// in `event_id`; unread counting uses the `(lamport, event_id)` order.
    ReadUpTo {
        event_id: EventId,
    },
    /// A message with attachments, and optionally a reply and mentions.
    ///
    /// The event carries only the attachment metadata (hash, size, MIME type,
    /// name). The bytes live in the content-addressed blob store and are
    /// fetched separately, so a message stays small no matter how large its
    /// files are, and a peer that never downloads a file still reads the
    /// conversation. A peer that predates this kind treats it as `Unknown`
    /// and drops it rather than rendering a message whose files it cannot
    /// represent, which is the same rule [`EventKind::MessageV2`] follows.
    MessageV3 {
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<Attachment>,
    },
    /// A named group of channels in the sidebar.
    ///
    /// The category's own id travels in the event envelope's `channel_id`, so
    /// it shares the [`ChannelId`] namespace and no new id type is needed. A
    /// category is metadata, not a place messages can be posted.
    CategoryCreated {
        name: String,
    },
    /// A channel that knows what it is and where it sits.
    ///
    /// `ChannelCreated` stays frozen for older peers; this kind adds the
    /// channel's [`ChannelKind`] and its optional parent category. A peer that
    /// predates it treats it as `Unknown`, which is the same compatibility rule
    /// the message variants follow.
    ChannelCreatedV2 {
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    },
    /// A channel that can also name the message it was opened from.
    ///
    /// This is the thread creation event. `parent_message` is `Some` exactly
    /// when `kind` is [`ChannelKind::Thread`]; the thread's parent channel is
    /// the channel that message belongs to, so it is not repeated here. A peer
    /// that predates the kind treats it as `Unknown` and keeps the bytes, the
    /// same compatibility rule [`EventKind::ChannelCreatedV2`] follows.
    ChannelCreatedV3 {
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>,
        parent_message: Option<EventId>,
    },
    /// Renames an existing channel. The target travels in `channel_id`.
    ///
    /// Any member may rename for now; Phase 2.1 makes this a permission once
    /// roles exist. Peers apply the greatest `(lamport, event_id)` rename, so a
    /// late joiner converges on the same name.
    ChannelRenamed {
        target: ChannelId,
        name: String,
    },
    /// Moves a channel into a category, or back to the root with `None`.
    ChannelMoved {
        target: ChannelId,
        parent: Option<ChannelId>,
    },
    /// Replaces the free-form profile of the event's author.
    ///
    /// The display name stays on [`EventKind::MemberRenamed`], so a peer that
    /// predates profiles still observes renames correctly. Like every other
    /// metadata event, the latest `(lamport, event_id)` profile for an author
    /// wins, which makes the result independent of import order.
    MemberProfileUpdated {
        about: String,
        pronouns: String,
        links: Vec<String>,
    },
    /// The same profile update with an image avatar.
    ///
    /// The avatar is a content hash in the guild's blob store. The old tag is
    /// still written when there is no avatar, so a peer that predates this tag
    /// keeps reading bio, pronouns and links and ignores the avatar.
    MemberProfileUpdatedV2 {
        about: String,
        pronouns: String,
        links: Vec<String>,
        avatar: AttachmentId,
    },
    /// Announces that its author opened a direct-message guild with `peer`.
    ///
    /// The event is appended to a shared guild both people already belong to,
    /// with `dm` in the payload rather than as the event's own guild. A peer
    /// that imports it can start a node for the same DM guild and join it once
    /// the opener's creation event has synced. The DM itself is an ordinary
    /// two-member guild, so messages, edits, deletes and membership all reuse
    /// the existing event paths.
    DirectMessageOpened {
        peer: AuthorId,
        dm: GuildId,
    },
    /// A join that carries the signed invite it redeemed.
    ///
    /// This is the proof-backed admission event. It reuses `MemberJoined`'s
    /// roster semantics, but the admission is durable: a peer that was offline
    /// at join time can verify the invite signature later. Peers that predate
    /// the kind see [`EventKind::Unknown`] and keep the bytes; they simply do
    /// not apply the roster row.
    ///
    /// The proof binds the code to this guild and, when the invite names one,
    /// to this author. Whether the invite's host was a member of the guild at
    /// this position is an import *policy* check and is deliberately not part
    /// of this structural type.
    MemberJoinedV2 {
        display_name: String,
        admission: AdmissionProof,
    },
    // --- roles and permissions (tags 33-44) -----------------------------
    //
    // The roles/permissions spec (Appendix A) proposed 20-31, but tag 20 is
    // already the reserved `RosterAdopted` marker and tag 32 is
    // `MemberJoinedV2`. Moving the block to 33-44 keeps all 12 role kinds
    // contiguous without renumbering a shipped tag, and leaves the spec's gap
    // (20-31) as the reservation it already is. A peer that predates these
    // kinds stores them as `Unknown` and forwards them untouched.
    /// Defines a role. The role id travels in the payload, never in
    /// `channel_id` (§2.1).
    RoleCreated {
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
        hoist: bool,
    },
    /// Replaces a role definition. A peer that predates this kind treats the
    /// whole event as `Unknown` rather than misapplying the fields.
    RoleUpdated {
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
        hoist: bool,
    },
    /// Tombstones a role definition. Overrides naming it stay and are inert.
    RoleDeleted {
        role_id: RoleId,
    },
    /// Grants `role_id` to the roster author `target`.
    RoleAssigned {
        role_id: RoleId,
        target: AuthorId,
    },
    /// Revokes the assignment of `role_id` from the roster author `target`.
    RoleRevoked {
        role_id: RoleId,
        target: AuthorId,
    },
    /// Sets the allow/deny bits of one role on one channel or category.
    ChannelOverrideSet {
        role_id: RoleId,
        target: ChannelId,
        allow: u64,
        deny: u64,
    },
    /// Removes the override for one role on one channel or category.
    ChannelOverrideCleared {
        role_id: RoleId,
        target: ChannelId,
    },
    /// Removes `target` from the roster. Advisory until admission enforcement
    /// lands; the roster row is tombstoned exactly like `MemberLeft`.
    MemberKicked {
        target: AuthorId,
        reason: String,
    },
    /// Removes `target` from the roster and records a local ban. `until` is an
    /// absolute Unix timestamp, or `None` for an indefinite ban.
    MemberBanned {
        target: AuthorId,
        until: Option<u64>,
        reason: String,
    },
    /// Records a timeout without touching the roster. `until` is an absolute
    /// Unix timestamp and is capped at 28 days from the event.
    MemberTimedOut {
        target: AuthorId,
        until: u64,
        reason: String,
    },
    /// Purges the message named by `target`. This is a new kind, not a widened
    /// `MessageDeleted`: an old peer that does not know it must not apply an
    /// author-delete to somebody else's message.
    MessagePurged {
        target: EventId,
        reason: String,
    },
    /// Moves founder authority to the roster author `target`.
    OwnershipTransferred {
        target: AuthorId,
    },
    // --- custom emoji and stickers (tags 46-47) --------------------------
    //
    // Appended after the role block (33-44) and the channel-created thread tag
    // (45), so no shipped tag moves. A peer that predates these kinds stores
    // them as `Unknown` and forwards them untouched, which is the same
    // compatibility rule every newer kind follows.
    /// Registers a guild expression whose image is a content-addressed blob.
    ///
    /// `name` is the guild-unique handle, `image` is the BLAKE3 hash that names
    /// the bytes in the blob store, and `kind` distinguishes an emoji from a
    /// sticker. Re-creating a tombstoned name is how a guild replaces one; a
    /// live name is refused by the local write path, and imports converge on
    /// the greatest `(lamport, event_id)` when two peers race.
    CustomEmojiCreated {
        name: String,
        image: AttachmentId,
        animated: bool,
        kind: EmojiKind,
    },
    /// Tombstones the custom expression named `name`.
    CustomEmojiDeleted {
        name: String,
    },
    // --- friends and direct-message privacy (tags 48-49) -----------------
    //
    // Appended after the custom-emoji block (46-47), so no shipped tag moves.
    // A peer that predates these kinds stores them as `Unknown` and forwards
    // them untouched, which is the same compatibility rule every newer kind
    // follows. Both events are appended to a shared context guild and carry
    // the relationship peer in the payload, so the log is the relationship
    // record and no server-side friend table is needed.
    /// Asks `peer` to become a friend.
    ///
    /// The event author is the requester and the payload names the other
    /// person. A local fold shows the author's view as outgoing and the peer's
    /// view as incoming. Accepting or declining is a separate
    /// [`EventKind::FriendResponded`] so either side's log tells the whole
    /// story without a mutable server row.
    FriendRequested {
        peer: AuthorId,
    },
    /// Answers a friend request from `peer`.
    ///
    /// `accepted = true` makes both sides friends; `false` clears an existing
    /// request or friendship (a removal). The event is folded by
    /// `(lamport, event_id)`, so a replayed log converges, and a local block is
    /// never overwritten.
    FriendResponded {
        peer: AuthorId,
        accepted: bool,
    },
}

/// Evidence that a [`EventKind::MemberJoinedV2`] redeemed a signed invite.
///
/// The proof is the invite itself: the host signature over the body is the
/// whole cryptographic statement, so verification is the existing invite
/// check plus the binding checks, with no new key type or dependency. The
/// invite id lives inside the body, so a single-use or replay cache keyed by
/// `(guild_id, invite_id)` can be rebuilt from the log.
///
/// This type does not consult the guild roster. "The host was a member at the
/// admission position" is the admission stage's rule, not a property of the
/// signed code, and keeping it out of here lets a log be read and verified
/// without the roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionProof {
    pub invite: Invite,
}

impl AdmissionProof {
    pub fn new(invite: Invite) -> Self {
        Self { invite }
    }

    /// The invite id the proof names, or `None` for a pre-version-3 body.
    pub fn invite_id(&self) -> Option<[u8; crate::invite::INVITE_ID_BYTES]> {
        self.invite
            .is_admission_capable()
            .then_some(self.invite.body.invite_id)
    }

    pub fn single_use(&self) -> bool {
        self.invite.body.single_use
    }

    pub fn invitee(&self) -> Option<AuthorId> {
        self.invite.body.invitee
    }

    /// Check that the code authorises `author` to join `guild_id`, as of the
    /// event timestamp `at`.
    ///
    /// This is the structural proof check: version, host signature, founder
    /// binding, guild equality, invitee equality and expiry against `at`. It
    /// intentionally does not check the roster, the invite's consumption or
    /// the seen set.
    pub fn verify_for(&self, guild_id: GuildId, author: AuthorId, at: u64) -> Result<()> {
        self.invite.verify_signed()?;
        let body = &self.invite.body;
        if !self.invite.is_admission_capable() {
            let got = match self.invite.legacy_version() {
                Some(version) => format!("legacy version {version}"),
                None => format!("\"{}\"", body.version),
            };
            return Err(CoreError::InvalidInput(format!(
                "admission proof requires an invite version {}, got {}",
                crate::invite::INVITE_VERSION,
                got
            )));
        }
        if body.guild_id != guild_id {
            return Err(CoreError::InvalidInput(
                "admission proof names another commune".to_string(),
            ));
        }
        if let Some(invitee) = body.invitee
            && invitee != author
        {
            return Err(CoreError::InvalidInput(
                "admission proof was minted for another author".to_string(),
            ));
        }
        if let Some(expires_at) = body.expires_at
            && at >= expires_at
        {
            return Err(CoreError::InvalidInput("invite has expired".to_string()));
        }
        Ok(())
    }
}

/// What a channel is for.
///
/// Text, announcement and thread channels carry messages today. Voice and forum
/// are declared so the sidebar, dialogs and event log can carry them now; media
/// sessions land in Phase 3 and forum threads after that, and until then the
/// frontends show an honest placeholder instead of pretending to join.
///
/// [`ChannelKind::Thread`] is a channel with a parent message, not a separate
/// event log: the thread's id is a normal [`ChannelId`] and its messages are
/// ordinary message events keyed by that id, so edits, reactions, replies,
/// search and history all work unchanged. The parent message is carried by
/// [`EventKind::ChannelCreatedV3`] and stored in the thread's parent row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ChannelKind {
    #[default]
    Text,
    Announcement,
    Voice,
    Forum,
    /// A channel opened from one message in a text channel. Threads do not
    /// nest: their parent message must belong to a non-thread text channel.
    Thread,
}

impl ChannelKind {
    /// A one-character terminal glyph, ASCII so every monospace face has it.
    pub const fn glyph(self) -> char {
        match self {
            ChannelKind::Text => '#',
            ChannelKind::Announcement => '!',
            ChannelKind::Voice => '~',
            ChannelKind::Forum => '?',
            ChannelKind::Thread => '>',
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            ChannelKind::Text => "text",
            ChannelKind::Announcement => "announcement",
            ChannelKind::Voice => "voice",
            ChannelKind::Forum => "forum",
            ChannelKind::Thread => "thread",
        }
    }

    /// Whether the channel can carry messages today. A voice or forum channel
    /// opens a placeholder rather than a transcript.
    pub const fn is_textual(self) -> bool {
        matches!(
            self,
            ChannelKind::Text | ChannelKind::Announcement | ChannelKind::Thread
        )
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "text" => Some(ChannelKind::Text),
            "announcement" | "announce" => Some(ChannelKind::Announcement),
            "voice" => Some(ChannelKind::Voice),
            "forum" => Some(ChannelKind::Forum),
            "thread" => Some(ChannelKind::Thread),
            _ => None,
        }
    }
}

/// What a custom expression is for.
///
/// An emoji is the ordinary inline image; a sticker is the same content-addressed
/// blob with a different rendering rule in a frontend. Both live in one guild
/// table, so a name is unique across the two kinds and a later re-create can
/// change the kind without a second event type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EmojiKind {
    #[default]
    Emoji,
    Sticker,
}

impl EmojiKind {
    pub const fn label(self) -> &'static str {
        match self {
            EmojiKind::Emoji => "emoji",
            EmojiKind::Sticker => "sticker",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "emoji" => Some(EmojiKind::Emoji),
            "sticker" => Some(EmojiKind::Sticker),
            _ => None,
        }
    }
}

/// The resolved form of one channel, with its kind and category joined from the
/// metadata event stream. [`ChannelMeta`] stays as it is so old stores and old
/// peers keep decoding; this is a view assembled by the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelView {
    pub id: ChannelId,
    pub guild_id: GuildId,
    pub name: String,
    pub created_by: AuthorId,
    pub created_at: u64,
    pub kind: ChannelKind,
    pub parent: Option<ChannelId>,
}

/// A thread resolved to the channel it lives in and the message it was opened
/// from.
///
/// [`ChannelView`] stays exactly as it was: adding a field there would break
/// every existing struct literal (including the GUI's) and every old postcard
/// caller. A thread is still a channel, so its view is embedded rather than
/// duplicated, and the two thread-only fields live here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadView {
    /// The thread's channel row and layout (kind is [`ChannelKind::Thread`]).
    pub channel: ChannelView,
    /// The text channel the parent message belongs to.
    pub parent_channel: ChannelId,
    /// The message the thread was opened from.
    pub parent_message: EventId,
}

/// A named channel category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryMeta {
    pub id: ChannelId,
    pub guild_id: GuildId,
    pub name: String,
    pub created_by: AuthorId,
    pub created_at: u64,
}

/// Upper bound on mentions carried by one message event.
///
/// Duplicates are removed before posting, so a single message can notify at
/// most this many distinct members. The cap keeps the event comfortably below
/// the record-size limits in the store.
pub const MAX_MENTIONS: usize = 50;

/// Upper bound on a reaction emoji string.
///
/// Most emoji are a handful of bytes, but a ZWJ sequence with modifiers can be
/// longer. The cap keeps a reaction from becoming a message-sized payload.
pub const MAX_EMOJI_BYTES: usize = 64;

/// Upper bound on the "about" text of a member profile.
pub const MAX_PROFILE_ABOUT_BYTES: usize = 2_000;
/// Upper bound on the pronouns field of a member profile.
pub const MAX_PROFILE_PRONOUNS_BYTES: usize = 64;
/// How many links one profile may carry.
pub const MAX_PROFILE_LINKS: usize = 5;
/// Upper bound on one profile link.
pub const MAX_PROFILE_LINK_BYTES: usize = 512;

/// Generate the grouping accessors from one list per accessor, so a new
/// message variant is named once and every accessor stays in step with it.
macro_rules! event_kind_accessors {
    (
        messages: [$($message:ident),* $(,)?],
        bodies: [$($body_variant:ident),* $(,)?],
        replies: [$($reply_variant:ident),* $(,)?],
        mentions: [$($mention_variant:ident),* $(,)?],
        attachments: [$($attachment_variant:ident),* $(,)?] $(,)?
    ) => {
        impl EventKind {
            pub fn is_message(&self) -> bool {
                matches!(self, $( EventKind::$message { .. } )|*)
            }

            pub fn message_body(&self) -> Option<&str> {
                match self {
                    $( EventKind::$body_variant { body, .. } => Some(body), )*
                    _ => None,
                }
            }

            pub fn reply_to(&self) -> Option<EventId> {
                match self {
                    $( EventKind::$reply_variant { reply_to, .. } => *reply_to, )*
                    _ => None,
                }
            }

            pub fn mentions(&self) -> &[AuthorId] {
                match self {
                    $( EventKind::$mention_variant { mentions, .. } => mentions, )*
                    _ => &[],
                }
            }

            /// Attachment metadata announced by this message, if it is one
            /// that can carry files. The bytes are not here: they are blobs
            /// keyed by [`crate::AttachmentId`] and fetched on demand.
            pub fn attachments(&self) -> &[Attachment] {
                match self {
                    $( EventKind::$attachment_variant { attachments, .. } => attachments, )*
                    _ => &[],
                }
            }
        }
    };
}

event_kind_accessors! {
    messages: [Message, MessageV2, MessageV3],
    bodies: [Message, MessageV2, MessageV3],
    replies: [MessageV2, MessageV3],
    mentions: [MessageV2, MessageV3],
    attachments: [MessageV3],
}

impl EventKind {
    pub fn mentions_author(&self, author: AuthorId) -> bool {
        self.mentions().contains(&author)
    }

    /// The message this reaction names, if the kind is a reaction.
    pub fn reaction_target(&self) -> Option<EventId> {
        match self {
            EventKind::ReactionAdded { target, .. } | EventKind::ReactionRemoved { target, .. } => {
                Some(*target)
            }
            _ => None,
        }
    }

    /// The emoji and whether it was added (`true`) or removed (`false`).
    pub fn reaction(&self) -> Option<(EventId, &str, bool)> {
        match self {
            EventKind::ReactionAdded { target, emoji } => Some((*target, emoji, true)),
            EventKind::ReactionRemoved { target, emoji } => Some((*target, emoji, false)),
            _ => None,
        }
    }
}

/// Define [`EventBody`] and its field-driven wire form together.
///
/// The struct, the serializer's field list and the deserializer's field list
/// all come from the same `fields` block, so a new envelope field cannot be
/// added to the struct while being left out of the wire shape. `kind` is kept
/// separate because version 1 writes it as one field while version 2 writes a
/// `(kind_tag, kind_payload)` pair.
macro_rules! event_body {
    (
        version: $version:ident,
        fields { $( $field:ident : $ty:ty ),* $(,)? }
        kind: $kind_field:ident : $kind_ty:ty,
        encode: $encode:path,
        decode: $decode:path $(,)?
    ) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct EventBody {
            $( pub $field: $ty, )*
            pub $kind_field: $kind_ty,
        }

        impl EventBody {
            /// The envelope's field names in wire order, followed by both
            /// version-2 kind fields and the version-1 kind field.
            const FIELDS: &'static [&'static str] = &[
                $( stringify!($field), )*
                stringify!($kind_field),
                "kind_tag",
                "kind_payload",
            ];
        }

        impl Serialize for EventBody {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                use serde::ser::SerializeStruct;

                // Postcard ignores the declared length, but CBOR (used on the
                // wire) writes a bounded map and rejects a mismatch, so the
                // count has to be exact for the layout being produced.
                let common_fields = [ $( stringify!($field) ),* ].len();
                let field_count = common_fields
                    + if self.$version == LEGACY_EVENT_VERSION { 1 } else { 2 };
                let mut state = serializer.serialize_struct("EventBody", field_count)?;
                $( state.serialize_field(stringify!($field), &self.$field)?; )*
                if self.$version == LEGACY_EVENT_VERSION {
                    state.serialize_field(stringify!($kind_field), &self.$kind_field)?;
                } else {
                    let (tag, payload) =
                        $encode(&self.$kind_field).map_err(serde::ser::Error::custom)?;
                    state.serialize_field("kind_tag", &tag)?;
                    state.serialize_field("kind_payload", &payload)?;
                }
                state.end()
            }
        }

        impl<'de> Deserialize<'de> for EventBody {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                use serde::de::{Error as DeError, MapAccess, SeqAccess, Visitor};

                struct BodyVisitor;

                impl<'de> Visitor<'de> for BodyVisitor {
                    type Value = EventBody;

                    fn expecting(
                        &self,
                        formatter: &mut fmt::Formatter<'_>,
                    ) -> fmt::Result {
                        formatter.write_str("an event body")
                    }

                    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
                    where
                        A: SeqAccess<'de>,
                    {
                        let mut index = 0usize;
                        $(
                            let $field = seq
                                .next_element()?
                                .ok_or_else(|| DeError::invalid_length(index, &self))?;
                            index += 1;
                        )*
                        let $kind_field = if $version == LEGACY_EVENT_VERSION {
                            seq.next_element()?
                                .ok_or_else(|| DeError::invalid_length(index, &self))?
                        } else {
                            let tag: u32 = seq
                                .next_element()?
                                .ok_or_else(|| DeError::invalid_length(index, &self))?;
                            index += 1;
                            let payload: Vec<u8> = seq
                                .next_element()?
                                .ok_or_else(|| DeError::invalid_length(index, &self))?;
                            $decode(tag, &payload).map_err(DeError::custom)?
                        };
                        Ok(EventBody { $( $field, )* $kind_field })
                    }

                    /// CBOR (the peer protocol) is self-describing: fields
                    /// arrive as a map keyed by name, in any order.
                    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
                    where
                        A: MapAccess<'de>,
                    {
                        let missing = |field: &'static str| DeError::missing_field(field);
                        $(
                            let mut $field: Option<$ty> = None;
                        )*
                        let mut $kind_field: Option<$kind_ty> = None;
                        let mut tag: Option<u32> = None;
                        let mut payload: Option<Vec<u8>> = None;

                        while let Some(key) = map.next_key::<String>()? {
                            $(
                                if key == stringify!($field) {
                                    $field = Some(map.next_value()?);
                                    continue;
                                }
                            )*
                            if key == stringify!($kind_field) {
                                $kind_field = Some(map.next_value()?);
                                continue;
                            }
                            match key.as_str() {
                                "kind_tag" => tag = Some(map.next_value()?),
                                "kind_payload" => payload = Some(map.next_value()?),
                                other => {
                                    return Err(DeError::unknown_field(other, EventBody::FIELDS));
                                }
                            }
                        }

                        $(
                            let $field = $field
                                .ok_or_else(|| missing(stringify!($field)))?;
                        )*
                        let $kind_field = if $version == LEGACY_EVENT_VERSION {
                            $kind_field.ok_or_else(|| missing(stringify!($kind_field)))?
                        } else {
                            let tag = tag.ok_or_else(|| missing("kind_tag"))?;
                            let payload = payload.ok_or_else(|| missing("kind_payload"))?;
                            $decode(tag, &payload).map_err(DeError::custom)?
                        };
                        Ok(EventBody { $( $field, )* $kind_field })
                    }
                }

                deserializer.deserialize_struct("EventBody", EventBody::FIELDS, BodyVisitor)
            }
        }
    };
}

event_body! {
    version: version,
    fields {
        version: u8,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
        author: AuthorId,
        seq: u64,
        lamport: u64,
        timestamp: u64,
        prev: Option<EventId>,
    }
    kind: kind: EventKind,
    encode: encode_kind,
    decode: decode_kind,
}

/// The version-2 wire form of one [`EventKind`] variant: a numeric tag plus
/// the canonical postcard bytes of its fields. This table is the single source
/// for the tag, the encoder and the decoder, so the three cannot drift apart.
macro_rules! event_kind_table {
    (
        $(
            $variant:ident $({ $($field:ident : $ty:ty),* $(,)? })?
            = $tag:literal
        ),* $(,)?
    ) => {
        impl EventKind {
            /// Every known kind with its wire tag, for the uniqueness test.
            pub const TAGS: &'static [(u32, &'static str)] = &[
                $( ($tag, stringify!($variant)), )*
            ];

            /// The tag written into a version-2 envelope. [`EventKind::Unknown`]
            /// carries the tag it was decoded from.
            pub fn tag(&self) -> u32 {
                match self {
                    $( EventKind::$variant $({ $($field: _),* })? => $tag, )*
                    EventKind::Unknown { tag, .. } => *tag,
                }
            }
        }

        fn encode_kind(
            kind: &EventKind,
        ) -> std::result::Result<(u32, Vec<u8>), postcard::Error> {
            let tag = kind.tag();
            let payload = match kind {
                $(
                    EventKind::$variant $({ $($field),* })? => {
                        // In postcard a one-field tuple encodes exactly like
                        // the bare value, and an empty tuple like nothing.
                        let fields = ($($($field,)*)?);
                        postcard::to_allocvec(&fields)?
                    }
                )*
                EventKind::Unknown { payload, .. } => payload.clone(),
            };
            Ok((tag, payload))
        }

        fn decode_kind(
            tag: u32,
            payload: &[u8],
        ) -> std::result::Result<EventKind, postcard::Error> {
            Ok(match tag {
                $(
                    $tag => {
                        let ($($($field,)*)?) =
                            postcard::from_bytes::<($($($ty,)*)?)>(payload)?;
                        EventKind::$variant $({ $($field),* })?
                    }
                )*
                _ => EventKind::Unknown {
                    tag,
                    payload: payload.to_vec(),
                },
            })
        }
    };
}

event_kind_table! {
    GuildCreated { name: String } = 0,
    ChannelCreated { name: String } = 1,
    MemberJoined { display_name: String } = 2,
    Message { body: String } = 3,
    MemberLeft = 4,
    MemberRenamed { display_name: String } = 5,
    MessageEdited { target: EventId, body: String } = 6,
    MessageDeleted { target: EventId } = 7,
    MessageV2 {
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>
    } = 8,
    ReactionAdded { target: EventId, emoji: String } = 9,
    ReactionRemoved { target: EventId, emoji: String } = 10,
    ReadUpTo { event_id: EventId } = 11,
    MessageV3 {
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<Attachment>
    } = 12,
    CategoryCreated { name: String } = 13,
    ChannelCreatedV2 {
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>
    } = 14,
    ChannelCreatedV3 {
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>,
        parent_message: Option<EventId>
    } = 45,
    ChannelRenamed { target: ChannelId, name: String } = 15,
    ChannelMoved { target: ChannelId, parent: Option<ChannelId> } = 16,
    MemberProfileUpdated {
        about: String,
        pronouns: String,
        links: Vec<String>
    } = 17,
    DirectMessageOpened { peer: AuthorId, dm: GuildId } = 18,
    MemberProfileUpdatedV2 {
        about: String,
        pronouns: String,
        links: Vec<String>,
        avatar: AttachmentId
    } = 19,
    MemberJoinedV2 {
        display_name: String,
        admission: AdmissionProof
    } = 32,
    RoleCreated {
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
        hoist: bool
    } = 33,
    RoleUpdated {
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
        hoist: bool
    } = 34,
    RoleDeleted { role_id: RoleId } = 35,
    RoleAssigned { role_id: RoleId, target: AuthorId } = 36,
    RoleRevoked { role_id: RoleId, target: AuthorId } = 37,
    ChannelOverrideSet {
        role_id: RoleId,
        target: ChannelId,
        allow: u64,
        deny: u64
    } = 38,
    ChannelOverrideCleared { role_id: RoleId, target: ChannelId } = 39,
    MemberKicked { target: AuthorId, reason: String } = 40,
    MemberBanned {
        target: AuthorId,
        until: Option<u64>,
        reason: String
    } = 41,
    MemberTimedOut {
        target: AuthorId,
        until: u64,
        reason: String
    } = 42,
    MessagePurged { target: EventId, reason: String } = 43,
    OwnershipTransferred { target: AuthorId } = 44,
    CustomEmojiCreated {
        name: String,
        image: AttachmentId,
        animated: bool,
        kind: EmojiKind
    } = 46,
    CustomEmojiDeleted { name: String } = 47,
    FriendRequested { peer: AuthorId } = 48,
    FriendResponded { peer: AuthorId, accepted: bool } = 49,
}

impl EventBody {
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        let body = self.canonical_bytes()?;
        let mut bytes = Vec::with_capacity(EVENT_SIGNING_DOMAIN.len() + body.len());
        bytes.extend_from_slice(EVENT_SIGNING_DOMAIN);
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    /// The message a hybrid event signature covers.
    ///
    /// It is the version-2 body plus the author's encoded ML-DSA-65 verifying
    /// key under a separate domain. Binding the key into the signed message
    /// stops a classical attacker from swapping the post-quantum part (and its
    /// key) on an otherwise authentic event: the Ed25519 part must cover the
    /// key too.
    pub fn hybrid_signing_bytes(&self, pq_key: &[u8]) -> Result<Vec<u8>> {
        let body = self.canonical_bytes()?;
        let mut bytes = Vec::with_capacity(
            EVENT_HYBRID_SIGNING_DOMAIN.len()
                + body.len()
                + EVENT_PQ_KEY_DOMAIN.len()
                + pq_key.len(),
        );
        bytes.extend_from_slice(EVENT_HYBRID_SIGNING_DOMAIN);
        bytes.extend_from_slice(&body);
        bytes.extend_from_slice(EVENT_PQ_KEY_DOMAIN);
        bytes.extend_from_slice(pq_key);
        Ok(bytes)
    }

    pub fn id(&self) -> Result<EventId> {
        let bytes = self.canonical_bytes()?;
        Ok(EventId(*blake3::hash(&bytes).as_bytes()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEvent {
    pub body: EventBody,
    pub signature: Vec<u8>,
}

impl SignedEvent {
    /// Sign a legacy Ed25519-only event.
    ///
    /// Kept for the dual-read window and for fixtures: an event written before
    /// the hybrid envelope is a 64-byte signature over the frozen
    /// [`EVENT_SIGNING_DOMAIN`] message. New writes use
    /// [`SignedEvent::sign_hybrid`].
    pub fn sign(body: EventBody, key: &SigningKey) -> Result<Self> {
        let signing_bytes = body.signing_bytes()?;
        let signature = key.sign(&signing_bytes);
        Ok(Self {
            body,
            signature: signature.to_bytes().to_vec(),
        })
    }

    /// Sign an event with the hybrid Ed25519 + ML-DSA-65 envelope.
    ///
    /// The envelope carries three parts: the Ed25519 signature, the ML-DSA-65
    /// signature and the author's encoded ML-DSA-65 verifying key. Both
    /// signature parts cover [`EventBody::hybrid_signing_bytes`], which includes
    /// the key, so the key cannot be substituted without breaking Ed25519.
    pub fn sign_hybrid(body: EventBody, keypair: &HybridKeypair) -> Result<Self> {
        let pq_key = keypair.public().ml_dsa_bytes();
        let signing_bytes = body.hybrid_signing_bytes(&pq_key)?;
        let mut signature = sign_hybrid(keypair, &signing_bytes);
        signature.parts.push(SignaturePart {
            scheme: SignatureScheme::MlDsa65VerifyingKey,
            bytes: pq_key,
        });
        Ok(Self {
            body,
            signature: signature.encode()?,
        })
    }

    pub fn id(&self) -> Result<EventId> {
        self.body.id()
    }

    /// Whether the signature blob has a shape this build can dispatch on.
    ///
    /// This is the cheap structural gate the log scanner uses before deciding
    /// that a record is valid data. It accepts the legacy 64-byte Ed25519 shape
    /// and the exact three-part hybrid envelope, and performs no cryptographic
    /// verification. An over-long blob is refused without decoding it.
    pub fn signature_has_known_shape(&self) -> bool {
        let len = self.signature.len();
        if len == LEGACY_SIGNATURE_BYTES {
            return true;
        }
        if len > MAX_EVENT_SIGNATURE_BYTES {
            return false;
        }
        match HybridSignature::decode(&self.signature) {
            Ok(signature) => {
                signature.parts.len() == 3
                    && signature.part(SignatureScheme::Ed25519).is_some()
                    && signature.part(SignatureScheme::MlDsa65).is_some()
                    && signature
                        .part(SignatureScheme::MlDsa65VerifyingKey)
                        .is_some()
            }
            Err(_) => false,
        }
    }

    /// Verify the event and return its id.
    ///
    /// The signature shape selects the rule:
    ///
    /// * exactly 64 bytes: legacy Ed25519 over [`EventBody::signing_bytes`];
    /// * any other accepted shape: the hybrid envelope. It must carry the
    ///   Ed25519 part, the ML-DSA-65 part and the ML-DSA-65 verifying key, and
    ///   every part must verify. A missing or invalid part is refused.
    ///
    /// Verification does not consult an identity file or a key registry, so a
    /// peer, a recovery scan and a local writer all apply the same rule.
    pub fn verify(&self) -> Result<EventId> {
        if !supported_event_version(self.body.version) {
            return Err(CoreError::InvalidInput(format!(
                "unsupported event version: {}",
                self.body.version
            )));
        }
        if self.signature.len() == LEGACY_SIGNATURE_BYTES {
            verify_signature(
                &self.body.author.0,
                &self.body.signing_bytes()?,
                &self.signature,
            )?;
        } else {
            self.verify_hybrid_signature()?;
        }
        self.id()
    }

    /// Verify a hybrid envelope against the author id and the carried key.
    fn verify_hybrid_signature(&self) -> Result<()> {
        if self.signature.len() > MAX_EVENT_SIGNATURE_BYTES {
            return Err(CoreError::EventSignatureTooLarge(self.signature.len()));
        }
        let signature = HybridSignature::decode(&self.signature)?;
        if signature.parts.len() != 3 {
            return Err(CoreError::InvalidSignature);
        }
        let ed25519 = signature
            .part(SignatureScheme::Ed25519)
            .ok_or(CoreError::InvalidSignature)?;
        let ml_dsa = signature
            .part(SignatureScheme::MlDsa65)
            .ok_or(CoreError::InvalidSignature)?;
        let pq_key = signature
            .part(SignatureScheme::MlDsa65VerifyingKey)
            .ok_or(CoreError::InvalidSignature)?;

        let message = self.body.hybrid_signing_bytes(pq_key)?;
        verify_signature(&self.body.author.0, &message, ed25519)?;
        verify_ml_dsa65_encoded(pq_key, &message, ml_dsa)?;
        Ok(())
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let event: Self = decode_canonical(bytes)?;
        // Bound the signature at the decode boundary as well as in `verify`:
        // an over-long blob is refused before any envelope work, whatever
        // carried it. The input length itself is bounded by the caller (the
        // log record cap or the network frame cap).
        if event.signature.len() > MAX_EVENT_SIGNATURE_BYTES {
            return Err(CoreError::EventSignatureTooLarge(event.signature.len()));
        }
        Ok(event)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuildMeta {
    pub id: GuildId,
    pub name: String,
    pub founder: AuthorId,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMeta {
    pub id: ChannelId,
    pub guild_id: GuildId,
    pub name: String,
    pub created_by: AuthorId,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    pub guild_id: GuildId,
    pub author: AuthorId,
    pub display_name: String,
    pub joined_at: u64,
}

/// Evidence that an author signed two events that cannot both extend the same
/// chain in one guild.
///
/// The store keeps one head per author per guild. An imported event whose
/// `prev` is not that head is refused, and the refusal is recorded here so
/// equivocation (two histories that fork at one sequence) is visible instead of
/// silently resolving to whichever event arrived first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrevConflict {
    pub guild_id: GuildId,
    pub author: AuthorId,
    /// The head the rejected event had to name, `None` for an author's first.
    pub expected: Option<EventId>,
    /// The predecessor the rejected event actually named.
    pub prev: Option<EventId>,
    /// The rejected event itself.
    pub event_id: EventId,
    pub seq: u64,
    pub lamport: u64,
    /// How many conflicting events this author has presented.
    pub count: u32,
}

/// The roster a guild fixed when it adopted proof-backed admission.
///
/// Written by a founder-signed marker event, so every peer converges on the
/// same admitted set. It is a record of intent, not an admission decision: the
/// store does not refuse events for non-members yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterAdoption {
    pub guild_id: GuildId,
    pub founder: AuthorId,
    pub members: Vec<AuthorId>,
    pub lamport: u64,
    pub event_id: EventId,
}

/// One admission recorded in a guild's log by a [`EventKind::MemberJoinedV2`].
///
/// This is the read-back view a single-use or replay cache is built from: it
/// names the redeeming author and the invite id, so a store can answer "has
/// this `(guild_id, invite_id)` already been used, and by whom" without a new
/// table. It records what the event says, not whether the admission is
/// authorised; that decision belongs to the import rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    pub guild_id: GuildId,
    pub author: AuthorId,
    pub invite_id: [u8; crate::invite::INVITE_ID_BYTES],
    pub single_use: bool,
    pub invitee: Option<AuthorId>,
    pub event_id: EventId,
    pub lamport: u64,
    pub timestamp: u64,
}

/// A member's profile resolved against their guild roster and event log.
///
/// The `about`, `pronouns` and `links` fields come from the latest
/// [`EventKind::MemberProfileUpdated`] by `(lamport, event_id)`, so every peer
/// resolves the same value regardless of arrival order. `display_name` and
/// `joined_at` come from the roster row (`MemberJoined`/`MemberRenamed`), which
/// keeps the name on its original event kind.
///
/// The derived fields are computed by folding the guild's log on demand rather
/// than maintained in a mutable table, so they cannot drift from the events:
/// `message_count` counts visible (not deleted) messages authored by this
/// member, and `last_activity` is the timestamp of their newest event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberProfile {
    pub guild_id: GuildId,
    pub author: AuthorId,
    pub display_name: String,
    pub about: String,
    pub pronouns: String,
    pub links: Vec<String>,
    /// The image blob for the newest V2 profile, or `None` for the identicon.
    pub avatar: Option<AttachmentId>,
    pub joined_at: u64,
    /// When the winning profile event was written, or `0` if the member has
    /// never published one.
    pub updated_at: u64,
    /// Visible messages authored by this member.
    pub message_count: u64,
    /// Timestamp of the newest event authored by this member, or `0` when the
    /// only trace is the implicit roster row from their first event.
    pub last_activity: u64,
}

/// One direct-message conversation as a frontend lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectConversation {
    pub guild: GuildMeta,
    pub peer: MemberInfo,
}

/// One local search result: a message with its folded body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub event: SignedEvent,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AuthorState {
    pub next_seq: u64,
    pub last_lamport: u64,
    pub prev: Option<EventId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GuildClock {
    pub last_lamport: u64,
}

pub fn now_unix() -> u64 {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    u64::try_from(now).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::signature::{HybridSignature, SignaturePart, SignatureScheme};

    /// Every known kind with a sample value, in tag order. `Unknown` is kept
    /// separate because its tag belongs to a newer peer, not this table.
    fn sample_kinds() -> Vec<(&'static str, EventKind)> {
        let target = EventId([8u8; 32]);
        let peer = AuthorId([9u8; 32]);
        vec![
            (
                "GuildCreated",
                EventKind::GuildCreated {
                    name: "council".to_string(),
                },
            ),
            (
                "ChannelCreated",
                EventKind::ChannelCreated {
                    name: "general".to_string(),
                },
            ),
            (
                "MemberJoined",
                EventKind::MemberJoined {
                    display_name: "alice".to_string(),
                },
            ),
            (
                "Message",
                EventKind::Message {
                    body: "hello".to_string(),
                },
            ),
            ("MemberLeft", EventKind::MemberLeft),
            (
                "MemberRenamed",
                EventKind::MemberRenamed {
                    display_name: "bob".to_string(),
                },
            ),
            (
                "MessageEdited",
                EventKind::MessageEdited {
                    target,
                    body: "edited".to_string(),
                },
            ),
            ("MessageDeleted", EventKind::MessageDeleted { target }),
            (
                "MessageV2",
                EventKind::MessageV2 {
                    body: "reply".to_string(),
                    reply_to: Some(target),
                    mentions: vec![peer],
                },
            ),
            (
                "ReactionAdded",
                EventKind::ReactionAdded {
                    target,
                    emoji: "ok".to_string(),
                },
            ),
            (
                "ReactionRemoved",
                EventKind::ReactionRemoved {
                    target,
                    emoji: "ok".to_string(),
                },
            ),
            ("ReadUpTo", EventKind::ReadUpTo { event_id: target }),
            (
                "MessageV3",
                EventKind::MessageV3 {
                    body: "files".to_string(),
                    reply_to: None,
                    mentions: vec![peer],
                    attachments: vec![Attachment {
                        hash: crate::AttachmentId([10u8; 32]),
                        size: 11,
                        mime: "text/plain".to_string(),
                        name: "note.txt".to_string(),
                    }],
                },
            ),
            (
                "CategoryCreated",
                EventKind::CategoryCreated {
                    name: "projects".to_string(),
                },
            ),
            (
                "ChannelCreatedV2",
                EventKind::ChannelCreatedV2 {
                    name: "standup".to_string(),
                    kind: ChannelKind::Voice,
                    parent: Some(ChannelId([11u8; 16])),
                },
            ),
            (
                "ChannelRenamed",
                EventKind::ChannelRenamed {
                    target: ChannelId([12u8; 16]),
                    name: "daily".to_string(),
                },
            ),
            (
                "ChannelMoved",
                EventKind::ChannelMoved {
                    target: ChannelId([13u8; 16]),
                    parent: None,
                },
            ),
            (
                "MemberProfileUpdated",
                EventKind::MemberProfileUpdated {
                    about: "builds".to_string(),
                    pronouns: "they".to_string(),
                    links: vec!["https://example.com".to_string()],
                },
            ),
            (
                "DirectMessageOpened",
                EventKind::DirectMessageOpened {
                    peer,
                    dm: GuildId([14u8; 32]),
                },
            ),
            (
                "MemberProfileUpdatedV2",
                EventKind::MemberProfileUpdatedV2 {
                    about: "builds".to_string(),
                    pronouns: "they".to_string(),
                    links: vec!["https://example.com".to_string()],
                    avatar: AttachmentId([9u8; 32]),
                },
            ),
            (
                "MemberJoinedV2",
                EventKind::MemberJoinedV2 {
                    display_name: "joiner".to_string(),
                    admission: AdmissionProof::new(
                        Invite::new(
                            GuildId([1u8; 32]),
                            "commune".to_string(),
                            &Identity::from_seed([4u8; 32]),
                            Vec::new(),
                            None,
                        )
                        .expect("mint a sample invite"),
                    ),
                },
            ),
            (
                "RoleCreated",
                EventKind::RoleCreated {
                    role_id: RoleId([15u8; 16]),
                    name: "mods".to_string(),
                    colour: 0x0011_2233,
                    position: 7,
                    permissions: 0b1_0000_0110,
                    hoist: true,
                },
            ),
            (
                "RoleUpdated",
                EventKind::RoleUpdated {
                    role_id: RoleId([15u8; 16]),
                    name: "moderators".to_string(),
                    colour: 0,
                    position: 8,
                    permissions: 0b10_0000_0110,
                    hoist: false,
                },
            ),
            (
                "RoleDeleted",
                EventKind::RoleDeleted {
                    role_id: RoleId([15u8; 16]),
                },
            ),
            (
                "RoleAssigned",
                EventKind::RoleAssigned {
                    role_id: RoleId([15u8; 16]),
                    target: peer,
                },
            ),
            (
                "RoleRevoked",
                EventKind::RoleRevoked {
                    role_id: RoleId([15u8; 16]),
                    target: peer,
                },
            ),
            (
                "ChannelOverrideSet",
                EventKind::ChannelOverrideSet {
                    role_id: RoleId([15u8; 16]),
                    target: ChannelId([16u8; 16]),
                    allow: 0b1,
                    deny: 0b10,
                },
            ),
            (
                "ChannelOverrideCleared",
                EventKind::ChannelOverrideCleared {
                    role_id: RoleId([15u8; 16]),
                    target: ChannelId([16u8; 16]),
                },
            ),
            (
                "MemberKicked",
                EventKind::MemberKicked {
                    target: peer,
                    reason: "spam".to_string(),
                },
            ),
            (
                "MemberBanned",
                EventKind::MemberBanned {
                    target: peer,
                    until: Some(1_000),
                    reason: "abuse".to_string(),
                },
            ),
            (
                "MemberTimedOut",
                EventKind::MemberTimedOut {
                    target: peer,
                    until: 2_000,
                    reason: "cool down".to_string(),
                },
            ),
            (
                "MessagePurged",
                EventKind::MessagePurged {
                    target,
                    reason: "off topic".to_string(),
                },
            ),
            (
                "OwnershipTransferred",
                EventKind::OwnershipTransferred { target: peer },
            ),
            (
                "ChannelCreatedV3",
                EventKind::ChannelCreatedV3 {
                    name: "follow-up".to_string(),
                    kind: ChannelKind::Thread,
                    parent: None,
                    parent_message: Some(target),
                },
            ),
            (
                "CustomEmojiCreated",
                EventKind::CustomEmojiCreated {
                    name: "party".to_string(),
                    image: AttachmentId([18u8; 32]),
                    animated: true,
                    kind: EmojiKind::Sticker,
                },
            ),
            (
                "CustomEmojiDeleted",
                EventKind::CustomEmojiDeleted {
                    name: "party".to_string(),
                },
            ),
            ("FriendRequested", EventKind::FriendRequested { peer }),
            (
                "FriendResponded",
                EventKind::FriendResponded {
                    peer,
                    accepted: true,
                },
            ),
        ]
    }

    fn golden_body(kind: EventKind) -> EventBody {
        EventBody {
            version: EVENT_VERSION,
            guild_id: GuildId([1u8; 32]),
            channel_id: Some(ChannelId([2u8; 16])),
            author: AuthorId([3u8; 32]),
            seq: 4,
            lamport: 5,
            timestamp: 6,
            prev: Some(EventId([7u8; 32])),
            kind,
        }
    }

    /// The twelve roles/moderation kinds, pinned per tag. A field reorder, a
    /// tag change or a tuple-shape change shows up as a byte diff here rather
    /// than as an unexplained incompatibility with a stored log.
    #[test]
    fn role_kind_wire_vectors_are_pinned() {
        let expected: &[(&str, &str)] = &[
            (
                "RoleCreated",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707211c0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f046d6f6473b3c44407860201",
            ),
            (
                "RoleUpdated",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070722200f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0a6d6f64657261746f72730008860400",
            ),
            (
                "RoleDeleted",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070723100f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f",
            ),
            (
                "RoleAssigned",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070724300f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0909090909090909090909090909090909090909090909090909090909090909",
            ),
            (
                "RoleRevoked",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070725300f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0909090909090909090909090909090909090909090909090909090909090909",
            ),
            (
                "ChannelOverrideSet",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070726220f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f101010101010101010101010101010100102",
            ),
            (
                "ChannelOverrideCleared",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070727200f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f10101010101010101010101010101010",
            ),
            (
                "MemberKicked",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070728250909090909090909090909090909090909090909090909090909090909090909047370616d",
            ),
            (
                "MemberBanned",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707072929090909090909090909090909090909090909090909090909090909090909090901e807056162757365",
            ),
            (
                "MemberTimedOut",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707072a2c0909090909090909090909090909090909090909090909090909090909090909d00f09636f6f6c20646f776e",
            ),
            (
                "MessagePurged",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707072b2a0808080808080808080808080808080808080808080808080808080808080808096f666620746f706963",
            ),
            (
                "OwnershipTransferred",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707072c200909090909090909090909090909090909090909090909090909090909090909",
            ),
        ];

        let kinds = sample_kinds();
        // The role block is not the tail of the sample list any more:
        // `ChannelCreatedV3` (tag 45) follows it. Find the block by name so a
        // later additive kind cannot silently shift this pin.
        let start = kinds
            .iter()
            .position(|(name, _)| *name == "RoleCreated")
            .expect("the role sample block is present");
        for (offset, (name, expected_hex)) in expected.iter().enumerate() {
            assert_eq!(kinds[start + offset].0, *name, "golden vector order");
            let actual = hex::encode(
                golden_body(kinds[start + offset].1.clone())
                    .canonical_bytes()
                    .unwrap(),
            );
            assert_eq!(&actual, expected_hex, "{name}");
        }
    }

    #[test]
    fn every_event_kind_round_trips_through_its_tag() {
        for (name, kind) in sample_kinds() {
            let (tag, payload) = encode_kind(&kind).unwrap();
            assert_eq!(tag, kind.tag(), "{name}");
            assert_eq!(decode_kind(tag, &payload).unwrap(), kind, "{name}");
        }

        let unknown = EventKind::Unknown {
            tag: 4242,
            payload: vec![0xAA, 1, 2, 3],
        };
        let (tag, payload) = encode_kind(&unknown).unwrap();
        assert_eq!(tag, 4242);
        assert_eq!(decode_kind(tag, &payload).unwrap(), unknown);
    }

    #[test]
    fn every_event_kind_has_a_unique_tag() {
        let mut tags = std::collections::BTreeSet::new();
        for (tag, name) in EventKind::TAGS {
            assert!(
                tags.insert(*tag),
                "tag {tag} is used more than once ({name})"
            );
        }
        // The sample list and the table must describe the same variants.
        assert_eq!(EventKind::TAGS.len(), sample_kinds().len());
    }

    /// The full version-2 envelope, pinned for every kind. A change to the
    /// field order, the tuple encoding or a tag shows up as a byte diff here
    /// rather than as an unexplained incompatibility with existing logs.
    #[test]
    fn event_body_wire_shape_is_pinned() {
        let expected: &[(&str, &str)] = &[
            (
                "GuildCreated",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707000807636f756e63696c",
            ),
            (
                "ChannelCreated",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070701080767656e6572616c",
            ),
            (
                "MemberJoined",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707020605616c696365",
            ),
            (
                "Message",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070703060568656c6c6f",
            ),
            (
                "MemberLeft",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070400",
            ),
            (
                "MemberRenamed",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707050403626f62",
            ),
            (
                "MessageEdited",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070627080808080808080808080808080808080808080808080808080808080808080806656469746564",
            ),
            (
                "MessageDeleted",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070707200808080808080808080808080808080808080808080808080808080808080808",
            ),
            (
                "MessageV2",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070848057265706c79010808080808080808080808080808080808080808080808080808080808080808010909090909090909090909090909090909090909090909090909090909090909",
            ),
            (
                "ReactionAdded",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070709230808080808080808080808080808080808080808080808080808080808080808026f6b",
            ),
            (
                "ReactionRemoved",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070a230808080808080808080808080808080808080808080808080808080808080808026f6b",
            ),
            (
                "ReadUpTo",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070b200808080808080808080808080808080808080808080808080808080808080808",
            ),
            (
                "MessageV3",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070c5e0566696c657300010909090909090909090909090909090909090909090909090909090909090909010a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0b0a746578742f706c61696e086e6f74652e747874",
            ),
            (
                "CategoryCreated",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070d090870726f6a65637473",
            ),
            (
                "ChannelCreatedV2",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070e1a077374616e64757002010b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
            ),
            (
                "ChannelRenamed",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707070f160c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c056461696c79",
            ),
            (
                "ChannelMoved",
                "0201010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304050601070707070707070707070707070707070707070707070707070707070707070710110d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d00",
            ),
            (
                "MemberProfileUpdated",
                "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707071121066275696c64730474686579011368747470733a2f2f6578616d706c652e636f6d",
            ),
            (
                "DirectMessageOpened",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707124009090909090909090909090909090909090909090909090909090909090909090e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e",
            ),
            (
                "Unknown",
                "02010101010101010101010101010101010101010101010101010101010101010101020202020202020202020202020202020303030303030303030303030303030303030303030303030303030303030303040506010707070707070707070707070707070707070707070707070707070707070707922104aa010203",
            ),
        ];

        let kinds = sample_kinds();
        for (index, (name, expected_hex)) in expected.iter().enumerate() {
            let kind = if *name == "Unknown" {
                EventKind::Unknown {
                    tag: 4242,
                    payload: vec![0xAA, 1, 2, 3],
                }
            } else {
                assert_eq!(kinds[index].0, *name, "golden vector order");
                kinds[index].1.clone()
            };
            let actual = hex::encode(golden_body(kind).canonical_bytes().unwrap());
            assert_eq!(&actual, expected_hex, "{name}");
        }

        assert_eq!(
            EventBody::FIELDS,
            [
                "version",
                "guild_id",
                "channel_id",
                "author",
                "seq",
                "lamport",
                "timestamp",
                "prev",
                "kind",
                "kind_tag",
                "kind_payload",
            ]
            .as_slice()
        );
    }

    fn hybrid_event(seed: u8) -> SignedEvent {
        let identity = Identity::from_seed([seed; 32]);
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: GuildId([1u8; 32]),
                channel_id: Some(ChannelId([2u8; 16])),
                author: identity.author_id(),
                seq: 1,
                lamport: 1,
                timestamp: 0,
                prev: None,
                kind: EventKind::Message {
                    body: "hybrid".to_string(),
                },
            })
            .unwrap()
    }

    /// An event written by the pre-hybrid path is still a 64-byte Ed25519
    /// signature and must verify after the change. That is the dual-read
    /// window: a store that predates hybrid signatures can still be read.
    #[test]
    fn a_legacy_ed25519_event_still_verifies() {
        let identity = Identity::from_seed([31u8; 32]);
        let body = EventBody {
            version: EVENT_VERSION,
            guild_id: GuildId([1u8; 32]),
            channel_id: Some(ChannelId([2u8; 16])),
            author: identity.author_id(),
            seq: 1,
            lamport: 1,
            timestamp: 0,
            prev: None,
            kind: EventKind::Message {
                body: "legacy".to_string(),
            },
        };
        let legacy = SignedEvent::sign(body.clone(), &SigningKey::from_bytes(&[31u8; 32])).unwrap();
        assert_eq!(legacy.signature.len(), LEGACY_SIGNATURE_BYTES);
        assert!(legacy.verify().is_ok());

        // The same body signed the new way also verifies; the two shapes coexist.
        let hybrid = identity.sign_body(body).unwrap();
        assert_ne!(hybrid.signature.len(), LEGACY_SIGNATURE_BYTES);
        assert!(hybrid.verify().is_ok());
    }

    /// Flipping any one of the Ed25519 part, the ML-DSA-65 part or the body is
    /// refused. The carried key is covered by the Ed25519 part as well.
    #[test]
    fn tampering_any_signature_part_is_refused() {
        let event = hybrid_event(32);
        let signature = HybridSignature::decode(&event.signature).unwrap();

        let replace = |parts: Vec<SignaturePart>| SignedEvent {
            body: event.body.clone(),
            signature: HybridSignature::new(parts).encode().unwrap(),
        };

        let mut ed = signature.clone();
        ed.parts[0].bytes[0] ^= 0x01;
        assert!(replace(ed.parts).verify().is_err(), "tampered Ed25519 part");

        let mut ml = signature.clone();
        ml.parts[1].bytes[0] ^= 0x01;
        assert!(
            replace(ml.parts).verify().is_err(),
            "tampered ML-DSA-65 part"
        );

        let mut key = signature.clone();
        key.parts[2].bytes[0] ^= 0x01;
        assert!(replace(key.parts).verify().is_err(), "tampered carried key");

        let mut body = event.clone();
        body.body.kind = EventKind::Message {
            body: "evil".to_string(),
        };
        assert!(body.verify().is_err(), "tampered body");

        // The unmodified event still verifies, so the refusals above are not a
        // blanket failure.
        assert!(event.verify().is_ok());
    }

    /// A hybrid envelope must carry both signature parts and the key part. A
    /// missing part is refused rather than treated as an Ed25519-only event.
    #[test]
    fn a_hybrid_signature_with_a_missing_part_is_refused() {
        let event = hybrid_event(33);
        let signature = HybridSignature::decode(&event.signature).unwrap();

        let without_key = SignedEvent {
            body: event.body.clone(),
            signature: HybridSignature::new(signature.parts[..2].to_vec())
                .encode()
                .unwrap(),
        };
        assert!(without_key.verify().is_err());

        let without_ml_dsa = SignedEvent {
            body: event.body.clone(),
            signature: HybridSignature::new(vec![
                signature.parts[0].clone(),
                signature.parts[2].clone(),
            ])
            .encode()
            .unwrap(),
        };
        assert!(without_ml_dsa.verify().is_err());
    }

    /// An unknown scheme and an over-long blob are distinct, stable refusals.
    #[test]
    fn unknown_scheme_and_over_long_signatures_are_refused_distinctly() {
        let event = hybrid_event(34);

        // Rewrite the key part's scheme id to one this build does not define.
        let mut bytes = event.signature.clone();
        let offset = 1
            + 1
            + (1 + 2 + crate::signature::ED25519_SIGNATURE_BYTES)
            + (1 + 2 + crate::signature::ML_DSA65_SIGNATURE_BYTES);
        bytes[offset] = 99;
        let unknown = SignedEvent {
            body: event.body.clone(),
            signature: bytes,
        };
        assert!(matches!(
            unknown.verify(),
            Err(CoreError::HybridSignature(
                crate::signature::SignatureError::UnknownScheme(99)
            ))
        ));

        let over_long = SignedEvent {
            body: event.body.clone(),
            signature: vec![0u8; MAX_EVENT_SIGNATURE_BYTES + 1],
        };
        assert!(matches!(
            over_long.verify(),
            Err(CoreError::EventSignatureTooLarge(n)) if n == MAX_EVENT_SIGNATURE_BYTES + 1
        ));
    }

    #[test]
    fn thread_is_a_textual_channel_kind() {
        let encoded = postcard::to_allocvec(&ChannelKind::Thread).unwrap();
        assert_eq!(
            postcard::from_bytes::<ChannelKind>(&encoded).unwrap(),
            ChannelKind::Thread
        );
        assert_eq!(ChannelKind::Thread.label(), "thread");
        assert_eq!(ChannelKind::Thread.glyph(), '>');
        assert!(ChannelKind::Thread.is_textual());
        assert_eq!(ChannelKind::from_name("thread"), Some(ChannelKind::Thread));
        assert_eq!(ChannelKind::from_name("Thread"), Some(ChannelKind::Thread));
    }

    /// The thread creation kind is a new tag, not a field added to
    /// `ChannelCreatedV2`, so this vector pins both the tag and the
    /// `(name, kind, parent, parent_message)` tuple.
    #[test]
    fn thread_creation_wire_vector_is_pinned() {
        let kind = EventKind::ChannelCreatedV3 {
            name: "follow-up".to_string(),
            kind: ChannelKind::Thread,
            parent: None,
            parent_message: Some(EventId([8u8; 32])),
        };
        let actual = hex::encode(golden_body(kind).canonical_bytes().unwrap());
        assert_eq!(
            actual,
            "020101010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030405060107070707070707070707070707070707070707070707070707070707070707072d2d09666f6c6c6f772d75700400010808080808080808080808080808080808080808080808080808080808080808"
        );
    }

    /// The two custom-emoji kinds use their own tags and round-trip through
    /// the version-2 `(tag, payload)` envelope like every other kind.
    #[test]
    fn custom_emoji_kinds_round_trip_with_their_tags() {
        let created = EventKind::CustomEmojiCreated {
            name: "party".to_string(),
            image: AttachmentId([19u8; 32]),
            animated: true,
            kind: EmojiKind::Sticker,
        };
        assert_eq!(created.tag(), 46);
        let (tag, created_payload) = encode_kind(&created).unwrap();
        assert_eq!(tag, 46);
        assert_eq!(decode_kind(tag, &created_payload).unwrap(), created);

        let deleted = EventKind::CustomEmojiDeleted {
            name: "party".to_string(),
        };
        assert_eq!(deleted.tag(), 47);
        let (tag, payload) = encode_kind(&deleted).unwrap();
        assert_eq!(tag, 47);
        assert_eq!(decode_kind(tag, &payload).unwrap(), deleted);

        // A pre-emoji peer sees an unknown tag and keeps the bytes verbatim.
        let unknown = decode_kind(99, &created_payload).unwrap();
        assert!(matches!(unknown, EventKind::Unknown { tag: 99, .. }));
    }

    #[test]
    fn emoji_kind_labels_and_names_are_stable() {
        assert_eq!(EmojiKind::Emoji.label(), "emoji");
        assert_eq!(EmojiKind::Sticker.label(), "sticker");
        assert_eq!(EmojiKind::from_name("sticker"), Some(EmojiKind::Sticker));
        assert_eq!(EmojiKind::from_name("EMOJI"), Some(EmojiKind::Emoji));
        assert_eq!(EmojiKind::from_name("picture"), None);
    }

    /// The legacy signing domain is frozen independently of the event version.
    /// If either the domain or the version-2 body layout changes, this fixed
    /// signature changes too, and every existing log stops verifying.
    #[test]
    fn the_frozen_signing_domain_matches_a_pinned_signature() {
        let identity = Identity::from_seed([21u8; 32]);
        let body = EventBody {
            version: EVENT_VERSION,
            guild_id: GuildId([1u8; 32]),
            channel_id: Some(ChannelId([2u8; 16])),
            author: identity.author_id(),
            seq: 4,
            lamport: 5,
            timestamp: 6,
            prev: Some(EventId([7u8; 32])),
            kind: EventKind::Message {
                body: "hello".to_string(),
            },
        };
        // The legacy path is what every pre-hybrid record used, so it keeps its
        // own frozen vector even though new writes are hybrid.
        let event = SignedEvent::sign(body, &SigningKey::from_bytes(&[21u8; 32])).unwrap();
        assert_eq!(event.signature.len(), LEGACY_SIGNATURE_BYTES);
        assert_eq!(
            hex::encode(&event.signature),
            "b21de480190b1be9ef9c17e8683ed5d4d2857cbe9ee47240a59c19c6b417f13a8f50a53cc67ce34172e54c5216dcb64f0b564761ea4414f50ed781a90e0fba04"
        );
        assert!(event.verify().is_ok());
    }

    /// A new write is a three-part hybrid envelope: Ed25519, ML-DSA-65 and the
    /// carried ML-DSA-65 verifying key. The `AuthorId` is still the Ed25519 key.
    #[test]
    fn new_events_sign_with_the_hybrid_envelope() {
        let identity = Identity::from_seed([21u8; 32]);
        let body = EventBody {
            version: EVENT_VERSION,
            guild_id: GuildId([1u8; 32]),
            channel_id: Some(ChannelId([2u8; 16])),
            author: identity.author_id(),
            seq: 4,
            lamport: 5,
            timestamp: 6,
            prev: Some(EventId([7u8; 32])),
            kind: EventKind::Message {
                body: "hello".to_string(),
            },
        };
        let event = identity.sign_body(body).unwrap();
        let signature = HybridSignature::decode(&event.signature).unwrap();
        assert_eq!(signature.parts.len(), 3);
        assert_eq!(
            signature.part(SignatureScheme::Ed25519).unwrap().len(),
            crate::signature::ED25519_SIGNATURE_BYTES
        );
        assert_eq!(
            signature.part(SignatureScheme::MlDsa65).unwrap().len(),
            crate::signature::ML_DSA65_SIGNATURE_BYTES
        );
        assert_eq!(
            signature
                .part(SignatureScheme::MlDsa65VerifyingKey)
                .unwrap()
                .len(),
            crate::signature::ML_DSA65_PUBLIC_KEY_BYTES
        );
        assert!(event.verify().is_ok());
    }
}
