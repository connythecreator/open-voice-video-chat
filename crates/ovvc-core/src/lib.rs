pub mod attachment;
pub mod coalesce;
pub mod diagnostic;
pub mod emoji;
pub mod error;
pub mod identity;
pub mod invite;
pub mod markdown;
pub mod media;
pub mod mentions;
pub mod model;
pub mod policy;
pub mod roles;
pub mod settings;
pub mod signature;
pub mod social;
pub mod storage;
pub mod timeline;

pub use attachment::{
    Attachment, AttachmentId, BLOB_CHUNK_BYTES, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_MIME_BYTES,
    MAX_ATTACHMENT_NAME_BYTES, MAX_ATTACHMENTS_PER_MESSAGE, attachment_for_file, hash_bytes,
    hash_reader, human_size, mime_for_path, safe_file_name, validate_attachments,
};
pub use coalesce::{CoalesceAction, Coalescer, DEFAULT_COALESCE_MS};
pub use diagnostic::{Diagnostic, ErrorClass};
pub use emoji::{
    CustomEmoji, EMOJI_NAME_TAKEN, EMOJI_NOT_FOUND, EmojiWrite, MAX_EMOJI_NAME_LEN,
    MIN_EMOJI_NAME_LEN, RESERVED_EMOJI_NAMES, is_reserved_emoji_name, is_valid_emoji_name,
    validate_emoji_name,
};
pub use error::{CoreError, Result};
pub use identity::Identity;
pub use invite::{INVITE_ID_BYTES, INVITE_VERSION, Invite, InviteBody, InviteId};
pub use media::{
    CallId, MAX_MEDIA_PACKET_BYTES, MAX_MEDIA_PLAINTEXT_BYTES, MAX_VIDEO_FRAME_BYTES,
    MEDIA_WIRE_OVERHEAD_BYTES,
};
pub use mentions::{has_mention_syntax, parse_mentions};
pub use model::{
    AdmissionProof, AdmissionRecord, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, DirectConversation, EVENT_VERSION, EmojiKind, EventBody, EventId, EventKind,
    GuildId, GuildMeta, LEGACY_SIGNATURE_BYTES, MAX_EMOJI_BYTES, MAX_EVENT_SIGNATURE_BYTES,
    MAX_MENTIONS, MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS,
    MAX_PROFILE_PRONOUNS_BYTES, MEMBER_JOINED_V2_KIND_TAG, MemberInfo, MemberProfile, PrevConflict,
    ROSTER_ADOPTED_KIND_TAG, RoleId, RosterAdoption, SearchHit, SignedEvent, ThreadView,
    decode_canonical, direct_guild_id, now_unix, supported_event_version,
};
pub use policy::{
    CallScope, ClientPolicyFloor, Discovery, GuildPolicy, GuildTopology, HardwareKeys, HubMode,
    HubPolicy, HubTrust, IdentityPolicy, KeyCustody, LowBandwidthTransport, MediaPolicy,
    MediaTopology, POLICY_VERSION, PaddingPolicy, PluginPolicy, RetentionPolicy, StoragePolicy,
    TimestampPolicy, TransportPolicy,
};
pub use roles::{
    AuthorizeFacts, BanStatus, DEFAULT_EVERYONE, MAX_OVERRIDES_PER_TARGET, MAX_REASON_BYTES,
    MAX_ROLE_NAME_BYTES, MAX_ROLE_POSITION, MAX_ROLES_PER_GUILD, MAX_TIMEOUT_SECS,
    ModerationAction, ModerationState, ModerationTarget, OWNERSHIP_NOT_IN_RELEASE, Permission,
    PermissionDenied, Rank, Role, RoleOverride, RoleWrite, TimeoutStatus, authorize,
    can_manage_definition, can_manage_role, can_moderate, denied, effective_permissions,
    everyone_role_id, highest_rank, roles_of,
};
pub use settings::{NotificationSettings, QuietHours};
pub use signature::{
    ED25519_SIGNATURE_BYTES, EventSignaturePolicy, HybridKeypair, HybridPublicKey, HybridSignature,
    HybridSigner, HybridVerifier, MAX_HYBRID_SIGNATURE_BYTES, MAX_SIGNATURE_PARTS,
    ML_DSA65_PUBLIC_KEY_BYTES, ML_DSA65_SIGNATURE_BYTES, SIGNATURE_ENVELOPE_VERSION,
    SignatureError, SignaturePart, SignatureResult, SignatureScheme, available_schemes,
    scheme_available, sign_hybrid, verify_hybrid, verify_ml_dsa65_encoded,
};
pub use social::{
    FriendEntry, FriendState, PresencePolicy, RequestPolicy, SocialGraph, SocialSettings,
};
pub use storage::{
    CreatedGuild, EventPage, IndexedDirectAnnouncement, SearchPage, SharedStorage, Storage,
    SyncCursor, shared_storage,
};
pub use timeline::{Reaction, ReplyRef, TimelineEntry, timeline};

/// Add an id to a preference list, or remove it, without duplicating it.
///
/// A frontend that sends the same toggle twice (a double click, or a retry
/// after a dropped connection) must not leave two copies in the file.
pub fn toggle_id<T: PartialEq>(list: &mut Vec<T>, id: T, present: bool) {
    if present {
        if !list.contains(&id) {
            list.push(id);
        }
    } else if let Some(index) = list.iter().position(|item| *item == id) {
        list.remove(index);
    }
}
