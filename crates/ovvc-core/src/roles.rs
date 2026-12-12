//! Roles, permission bits, and the pure permission evaluation.
//!
//! Everything here is pure: no store access, no `async`. A caller resolves the
//! author's role list and the overrides for one channel/category (the store
//! does that) and hands them to [`effective_permissions`].
//!
//! # Compute order (verbatim from the spec, §2.5)
//!
//! ```text
//! 1. Founder floor. Absolute, non-revocable.
//!    if author == g.founder { return u64::MAX; }
//!
//! 2. Base bits: union of every role the member holds, @everyone included.
//!    let mut bits = 0u64;
//!    for role_id in g.roles_of(author) {        // includes everyone_role_id
//!        if let Some(role) = g.role(role_id) { bits |= role.permissions; }
//!    }
//!
//! 3. Administrator bypass ignores overrides, not membership.
//!    if bits & ADMINISTRATOR != 0 { return u64::MAX; }
//!
//! 4. No channel context: base bits only (guild-level checks).
//!    let Some(channel) = channel else { return bits };
//!
//! 5. Category level, then channel level. Both levels apply; the channel
//!    level is more specific and can re-allow a category deny.
//!    if let Some(parent) = channel.parent { bits = apply_level(g, author, parent, bits); }
//!    bits = apply_level(g, author, channel.id, bits);
//!    bits
//!
//! fn apply_level(g: &GuildRoles, author: AuthorId, target: ChannelId, bits: u64) -> u64 {
//!     let (mut allow, mut deny) = (0u64, 0u64);
//!     for role_id in g.roles_of(author) {
//!         if let Some(o) = g.override_for(target, role_id) {
//!             allow |= o.allow;
//!             deny  |= o.deny;
//!         }
//!     }
//!     (bits | allow) & !deny          // deny applied last: deny wins within a level
//! }
//! ```
//!
//! The function below is that algorithm with the `GuildRoles` indirection
//! replaced by two slices: `roles` is the role list of the holder (including
//! `@everyone`, because the caller writes it as `{everyone} ∪ assigned`) and
//! `overrides` is every override for the named channel and category. The
//! caller compares `author == guild.founder` and passes the answer as
//! `is_founder`, because the pure function has no author identity.

use std::collections::BTreeSet;
use std::fmt;

use crate::model::{AuthorId, ChannelId, EventId, EventKind, GuildId, RoleId};

/// The frozen permission bit set (§4.1).
///
/// Bits are numbered once and never reused. A bit added in a later increment
/// is granted automatically to the founder and to an administrator because
/// both return `u64::MAX`, so every check must be written as `bits & BIT != 0`
/// and never as an equality against a known mask.
///
/// Bits 19-63 are undefined: a writer must leave them zero
/// ([`Permission::has_unknown_bits`]) and every reader ignores them, because an
/// older peer cannot deny a bit whose meaning it does not know.
pub struct Permission;

impl Permission {
    /// See a channel in the sidebar and read its history.
    pub const VIEW_CHANNEL: u64 = 1 << 0;
    /// Post, edit own, delete own, reply, react.
    pub const SEND_MESSAGES: u64 = 1 << 1;
    /// Purge other authors' messages and time a member out.
    pub const MANAGE_MESSAGES: u64 = 1 << 2;
    /// Create, rename, move channels and categories.
    pub const MANAGE_CHANNELS: u64 = 1 << 3;
    pub const KICK_MEMBERS: u64 = 1 << 4;
    pub const BAN_MEMBERS: u64 = 1 << 5;
    /// Create, update and delete roles; assign, revoke; set overrides.
    pub const MANAGE_ROLES: u64 = 1 << 6;
    pub const VOICE_CONNECT: u64 = 1 << 7;
    /// Send media and be unmuted.
    pub const VOICE_SPEAK: u64 = 1 << 8;
    /// Reserved: may use `@everyone` once the mention parser exists.
    pub const MENTION_EVERYONE: u64 = 1 << 9;
    /// All bits, ignores overrides. A bypass, not an override (§2.5).
    pub const ADMINISTRATOR: u64 = 1 << 10;
    /// Reserved: guild name, audit policy, roster adoption.
    pub const MANAGE_GUILD: u64 = 1 << 11;
    pub const CREATE_INVITE: u64 = 1 << 12;
    /// Open a thread under a message in a text channel (Phase 2.5).
    pub const CREATE_THREADS: u64 = 1 << 13;
    /// Create and delete guild emoji and stickers (Phase 2.6).
    ///
    /// This is the bit the roles spec reserved for 2.6; the emoji work names it
    /// [`Permission::MANAGE_EXPRESSIONS`] as well, because both an emoji and a
    /// sticker are "expressions". The two names are the same bit, so a guild
    /// that already granted the reserved bit grants the new right.
    pub const MANAGE_EMOJI: u64 = 1 << 14;
    /// Alias for [`Permission::MANAGE_EMOJI`].
    ///
    /// Both an emoji and a sticker are guild expressions, so the permission
    /// reads more naturally under this name while the stored bit stays 14.
    pub const MANAGE_EXPRESSIONS: u64 = Self::MANAGE_EMOJI;
    /// Reserved for the plugin lane.
    pub const MANAGE_PLUGINS: u64 = 1 << 15;
    /// Reserved: files are allowed today.
    pub const ATTACH_FILES: u64 = 1 << 16;
    /// Reserved: reactions are allowed today.
    pub const ADD_REACTIONS: u64 = 1 << 17;
    /// Manage the commune's peer map: storage trust and manual election
    /// priority. Granted to the founder and to an administrator automatically;
    /// a custom role can grant it on its own.
    pub const MANAGE_PEERS: u64 = 1 << 18;

    /// Every bit this release defines. Bits 19-63 are future.
    pub const KNOWN_MASK: u64 = (1 << 19) - 1;

    /// Whether `bits` names a bit this release does not define.
    ///
    /// The write path rejects such a bit; the read path ignores it.
    pub const fn has_unknown_bits(bits: u64) -> bool {
        bits & !Self::KNOWN_MASK != 0
    }
}

/// The base permission set every member holds through `@everyone` (§4.2).
///
/// This reproduces what every member could do before roles existed, except
/// channel management: `MANAGE_CHANNELS` is deliberately absent, which is the
/// documented behaviour change in §4.2.
pub const DEFAULT_EVERYONE: u64 = Permission::VIEW_CHANNEL
    | Permission::SEND_MESSAGES
    | Permission::VOICE_CONNECT
    | Permission::VOICE_SPEAK
    | Permission::MENTION_EVERYONE
    | Permission::CREATE_INVITE
    | Permission::CREATE_THREADS
    | Permission::ATTACH_FILES
    | Permission::ADD_REACTIONS;

/// Upper bound on a role name, in bytes (§3.5). Kept below the store's
/// `MAX_NAME_BYTES` so a role name can never be the widest name in the log.
pub const MAX_ROLE_NAME_BYTES: usize = 64;
/// Upper bound on a moderation reason, in bytes (§3.5).
pub const MAX_REASON_BYTES: usize = 256;
/// Discord's timeout cap, in seconds (§3.4).
pub const MAX_TIMEOUT_SECS: u64 = 28 * 24 * 60 * 60;
/// Roles one guild may define (§3.5). Sized to this project rather than
/// Discord's 250 (decision Q9b, 2026-12-11).
pub const MAX_ROLES_PER_GUILD: usize = 64;
/// Overrides one channel or category may carry (§3.5). Sized to this project
/// rather than Discord's 100 (decision Q9b, 2026-12-11).
pub const MAX_OVERRIDES_PER_TARGET: usize = 32;
/// Highest role position a role may carry (§2.2).
pub const MAX_ROLE_POSITION: u32 = 999;

/// The stable refusal for a new `OwnershipTransferred` in v1.
///
/// The tag stays decodable so a log that already contains one replays, but no
/// writer exists and the local/import gate refuses a new event (decision Q6b,
/// 2026-12-11).
pub const OWNERSHIP_NOT_IN_RELEASE: &str = "ownership transfer is not in this release";

/// Domain separator for the deterministic `@everyone` role id (§2.3).
const EVERYONE_ROLE_DOMAIN: &[u8] = b"ovvc/role/everyone/v1\0";

/// The implicit `@everyone` role id of a guild.
///
/// `blake3("ovvc/role/everyone/v1\0" || guild_id)[0..16]`, so every peer
/// derives the same id and a guild that has never seen a role event still has
/// a well-defined base permission set. This id is never assignable: everyone
/// already holds the role implicitly.
pub fn everyone_role_id(guild_id: GuildId) -> RoleId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(EVERYONE_ROLE_DOMAIN);
    hasher.update(guild_id.as_bytes());
    let hash = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&hash.as_bytes()[..16]);
    RoleId(out)
}

/// One role definition (§2.2).
///
/// The guild is implicit: rows live in that guild's shard and `@everyone` is
/// derived per guild. `permissions` is allow-only; deny exists only in channel
/// overrides. `hoist` is rendering-only and has no authorization meaning.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Role {
    pub id: RoleId,
    pub name: String,
    pub colour: u32,
    pub position: u32,
    pub permissions: u64,
    pub hoist: bool,
}

/// One channel or category override for one role (§2.4).
///
/// `target` names a channel or a category; they share one id space, and the
/// store decides which one it is. A bit present in both `allow` and `deny` is
/// a deny, and the write path clears it from `allow` so the stored row is
/// canonical.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RoleOverride {
    pub role_id: RoleId,
    pub target: ChannelId,
    pub allow: u64,
    pub deny: u64,
}

/// One durable role write requested of a daemon (§3 event set).
///
/// A frontend sends this over IPC; the daemon allocates an id for `Create`,
/// maps every variant to the signed event the log carries, signs it as the
/// local identity and appends it through the same local gate an imported event
/// passes. The type lives here rather than in the IPC crate so the store can
/// implement the write and the wire can carry it without two definitions.
///
/// `Create` deliberately carries no id: the daemon allocates one, so a
/// frontend cannot choose an id that collides with `@everyone` or another
/// guild's role. `hoist` is rendering-only and is not writable in v1; a
/// `Update` preserves the stored value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RoleWrite {
    /// Create a role and return the signed `RoleCreated` event.
    Create {
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
    },
    /// Replace a role definition and return the signed `RoleUpdated` event.
    Update {
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
    },
    /// Tombstone a role and return the signed `RoleDeleted` event.
    Delete { role_id: RoleId },
    /// Grant a role to a roster author and return the signed `RoleAssigned`.
    Assign { role_id: RoleId, target: AuthorId },
    /// Revoke a role from a roster author and return `RoleRevoked`.
    Revoke { role_id: RoleId, target: AuthorId },
    /// Set one role's allow/deny bits on a channel or category and return the
    /// signed `ChannelOverrideSet`. A bit in both masks is normalised to deny
    /// (`allow &= !deny`) so the stored row is canonical (§2.4 rule 1).
    OverrideSet {
        role_id: RoleId,
        target_channel: ChannelId,
        allow: u64,
        deny: u64,
    },
    /// Remove one role's override on a channel or category. The daemon writes
    /// a `ChannelOverrideCleared` event and answers `Unit` rather than
    /// returning it (§3.2's tombstone rules).
    OverrideClear {
        role_id: RoleId,
        target_channel: ChannelId,
    },
}

/// One durable moderation write requested of a daemon (§3.4, stage 5).
///
/// A frontend sends this over IPC; the daemon maps every variant to the signed
/// event the log carries, signs it as the local identity and appends it through
/// the same local gate an imported event passes. A refused action returns the
/// gate's error and writes nothing.
///
/// `until` is an absolute Unix timestamp. `Ban` may omit it for an indefinite
/// ban; `Timeout` always carries one and is capped by [`MAX_TIMEOUT_SECS`].
/// `Purge` names the message event, not its author.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ModerationAction {
    /// Remove `target` from the roster and return the signed `MemberKicked`.
    Kick { target: AuthorId, reason: String },
    /// Remove `target` from the roster, record a ban and return
    /// `MemberBanned`.
    Ban {
        target: AuthorId,
        until: Option<u64>,
        reason: String,
    },
    /// Record a timeout without touching the roster and return
    /// `MemberTimedOut`.
    Timeout {
        target: AuthorId,
        until: u64,
        reason: String,
    },
    /// Hide the message named by `target` for everyone and return
    /// `MessagePurged`.
    Purge { target: EventId, reason: String },
}

/// One active ban as the read model reports it.
///
/// `until: None` is an indefinite ban. An expired row is not returned at all:
/// the read model answers the question "is this in force now", not "was it
/// ever recorded".
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BanStatus {
    pub until: Option<u64>,
    pub reason: String,
}

/// One active timeout as the read model reports it.
///
/// The timeout's deadline is always present and absolute; an expired row is
/// filtered out by the backend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimeoutStatus {
    pub until: u64,
    pub reason: String,
}

/// The caller's own moderation state (§2.9, stage 5 read model).
///
/// Both fields are `None` when the corresponding action is not in force, which
/// includes an expired ban or timeout. The type deliberately carries no
/// permission bits: being banned is a local refusal, not a role.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModerationState {
    pub ban: Option<BanStatus>,
    pub timeout: Option<TimeoutStatus>,
}

impl ModerationState {
    /// Whether neither a ban nor a timeout is in force.
    pub fn is_empty(&self) -> bool {
        self.ban.is_none() && self.timeout.is_none()
    }
}

/// Hierarchy rank: `(position, role_id bytes)`, higher wins (§2.6).
///
/// Field order is the comparison order. The role id breaks position ties so
/// two peers with colliding positions still agree on who is higher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank {
    pub position: u32,
    pub role_id: RoleId,
}

impl Rank {
    pub fn of(role: &Role) -> Self {
        Self {
            position: role.position,
            role_id: role.id,
        }
    }
}

/// The highest rank among `roles`, excluding `@everyone` (§2.6).
///
/// A member with no roles therefore has no rank and cannot moderate anyone.
pub fn highest_rank(guild_id: GuildId, roles: &[Role]) -> Option<Rank> {
    let everyone = everyone_role_id(guild_id);
    roles
        .iter()
        .filter(|role| role.id != everyone)
        .map(Rank::of)
        .max()
}

/// The permission bits `roles` grant in `channel`/`category`, per §2.5.
///
/// `roles` is the holder's role list, including `@everyone`: write it as
/// `{everyone} ∪ assigned_roles`. `overrides` holds every override for the
/// given channel and category; the function selects the ones naming a role the
/// holder has. `channel` is `None` for a guild-level check, which returns the
/// base bits and ignores `category`.
pub fn effective_permissions(
    is_founder: bool,
    roles: &[Role],
    overrides: &[RoleOverride],
    channel: Option<ChannelId>,
    category: Option<ChannelId>,
) -> u64 {
    // 1. Founder floor. Absolute, non-revocable.
    if is_founder {
        return u64::MAX;
    }

    // 2. Base bits: union of every role the member holds, @everyone included.
    let mut bits = 0u64;
    for role in roles {
        bits |= role.permissions;
    }

    // 3. Administrator bypass ignores overrides, not membership.
    if bits & Permission::ADMINISTRATOR != 0 {
        return u64::MAX;
    }

    // 4. No channel context: base bits only (guild-level checks).
    let Some(channel) = channel else {
        return bits;
    };

    // 5. Category level, then channel level. Both levels apply; the channel
    //    level is more specific and can re-allow a category deny.
    if let Some(parent) = category {
        bits = apply_level(roles, overrides, parent, bits);
    }
    apply_level(roles, overrides, channel, bits)
}

/// Apply one override level: union the allow and deny bits of every override
/// naming a role the holder has, then `(bits | allow) & !deny`.
fn apply_level(roles: &[Role], overrides: &[RoleOverride], target: ChannelId, bits: u64) -> u64 {
    let held: BTreeSet<RoleId> = roles.iter().map(|role| role.id).collect();
    let (mut allow, mut deny) = (0u64, 0u64);
    for role_override in overrides {
        if role_override.target == target && held.contains(&role_override.role_id) {
            allow |= role_override.allow;
            deny |= role_override.deny;
        }
    }
    (bits | allow) & !deny
}

/// Whether `actor` may create, update, delete, assign or revoke `target`
/// (§2.6).
///
/// The two conditions on the non-founder branch are deliberately separate:
/// the target role must rank strictly below the actor's highest role **and**
/// its permission bits must be a subset of the actor's. The first stops an
/// actor assigning a role at or above their own; the second stops them minting
/// a bit they do not hold (divergence D5).
pub fn can_manage_role(
    is_founder: bool,
    actor_bits: u64,
    actor_highest: Option<Rank>,
    guild_id: GuildId,
    target: &Role,
) -> bool {
    can_manage_definition(
        is_founder,
        guild_id,
        actor_bits,
        actor_highest,
        target.id,
        target.position,
        target.permissions,
    )
}

/// The definition-level form of [`can_manage_role`].
///
/// The event carries a role's id, position and bits before any `Role` row has
/// been built (a `RoleCreated` cannot read the row it is about to write), so
/// the same three checks are expressed over those fields directly.
#[allow(clippy::too_many_arguments)]
pub fn can_manage_definition(
    is_founder: bool,
    guild_id: GuildId,
    actor_bits: u64,
    actor_highest: Option<Rank>,
    role_id: RoleId,
    position: u32,
    permissions: u64,
) -> bool {
    if is_founder {
        return true;
    }
    if actor_bits & Permission::MANAGE_ROLES == 0 {
        return false;
    }
    if role_id == everyone_role_id(guild_id) {
        // `@everyone` is derived and implicit; it is not a manageable row.
        return false;
    }
    let Some(actor_rank) = actor_highest else {
        return false;
    };
    // Strictly below: equal rank and a higher target are both refused.
    // `@everyone` is position zero, which every real role outranks.
    Rank { position, role_id } < actor_rank && permissions & !actor_bits == 0
}

/// Whether `actor` may kick, ban, time out or purge `target` (§2.6).
///
/// `required` is the bit the action needs (`KICK_MEMBERS`, `BAN_MEMBERS` or
/// `MANAGE_MESSAGES`). The founder is exempt in both directions: the founder
/// may act on everyone, and nobody may act on the founder.
pub fn can_moderate(
    is_founder: bool,
    target_is_founder: bool,
    actor_bits: u64,
    required: u64,
    actor_highest: Option<Rank>,
    target_highest: Option<Rank>,
) -> bool {
    if is_founder {
        return true;
    }
    if target_is_founder {
        return false;
    }
    if actor_bits & required == 0 {
        return false;
    }
    match (actor_highest, target_highest) {
        (Some(actor), Some(target)) => actor > target,
        // A member with no roles ranks below every real role, so any ranked
        // actor outranks them. An unranked actor still cannot moderate anyone.
        (Some(_), None) => true,
        _ => false,
    }
}

/// The role list of one member: `{everyone} ∪ assigned_roles` (§2.3).
///
/// Kept here as a pure helper so a caller cannot forget `@everyone` and
/// accidentally make an `@everyone` channel override stop applying.
pub fn roles_of(
    guild_id: GuildId,
    everyone: Role,
    assigned: impl IntoIterator<Item = Role>,
) -> Vec<Role> {
    let mut roles = vec![everyone];
    let everyone_id = everyone_role_id(guild_id);
    for role in assigned {
        if role.id != everyone_id && !roles.iter().any(|held| held.id == role.id) {
            roles.push(role);
        }
    }
    roles
}

/// Stable refusal classes, one per refusal (§5.1).
///
/// The wording is a contract: the CLI prints store and peer errors verbatim,
/// and tests assert on these strings, so append detail after a colon rather
/// than rewording one.
pub mod denied {
    pub const SEND_MESSAGES: &str = "send messages";
    pub const EDIT_MESSAGES: &str = "edit messages";
    pub const DELETE_MESSAGES: &str = "delete messages";
    pub const ADD_REACTIONS: &str = "add reactions";
    pub const MARK_READ: &str = "mark channel read";
    pub const MANAGE_MESSAGES: &str = "manage messages";
    pub const TIME_MEMBERS_OUT: &str = "time members out";
    pub const MANAGE_CHANNELS: &str = "manage channels";
    pub const CREATE_THREADS: &str = "create threads";
    pub const KICK_MEMBERS: &str = "kick members";
    pub const BAN_MEMBERS: &str = "ban members";
    pub const MANAGE_ROLES: &str = "manage roles";
    pub const VIEW_CHANNEL: &str = "view channel";
    pub const VOICE_CONNECT: &str = "connect to voice";
    pub const VOICE_SPEAK: &str = "speak in voice";
    pub const TRANSFER_OWNERSHIP: &str = "transfer ownership";
    pub const MANAGE_EMOJI: &str = "manage emoji";
}

/// A refused authorization, carrying the refusal class and enough context to
/// name what was refused (§5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionDenied {
    pub class: &'static str,
    pub guild_id: GuildId,
    pub channel_id: Option<ChannelId>,
}

impl PermissionDenied {
    pub const fn new(
        class: &'static str,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
    ) -> Self {
        Self {
            class,
            guild_id,
            channel_id,
        }
    }
}

impl fmt::Display for PermissionDenied {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("permission denied: ")?;
        formatter.write_str(self.class)?;
        write!(formatter, " (commune {}", self.guild_id)?;
        if let Some(channel_id) = self.channel_id {
            write!(formatter, ", channel {channel_id}")?;
        }
        formatter.write_str(")")
    }
}

impl std::error::Error for PermissionDenied {}

/// The moderation target, resolved by the store at the evaluation position.
///
/// `is_founder` and `highest` are the two facts [`can_moderate`] needs and the
/// pure function cannot derive from the actor's side.
#[derive(Debug, Clone, Copy)]
pub struct ModerationTarget {
    pub is_founder: bool,
    pub highest: Option<Rank>,
}

/// Facts the store resolves from the event and the role state.
///
/// Defaults are the shape most kinds need: no target role, no moderation
/// target and no ownership answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthorizeFacts<'a> {
    /// The role this event defines, updates, deletes, assigns or revokes.
    pub target_role: Option<&'a Role>,
    /// The same role as it stood before a `RoleUpdated`, when it existed.
    pub prior_role: Option<&'a Role>,
    /// `Some(false)` refuses an edit/delete of another author's message;
    /// `None` means the target has not synced yet, so ownership is unknown and
    /// the import stays an inert orphan.
    pub owns_target: Option<bool>,
    /// Present for the moderation kinds that name an author.
    pub target: Option<ModerationTarget>,
}

/// The shared authorization gate for both write paths (§5.1, §5.3).
///
/// `roles` is the actor's role list including `@everyone`, `overrides` holds
/// every override for `channel` and `category`, and `channel`/`category` are
/// `None` for a guild-level check. Membership is deliberately **not** checked
/// here: both callers check it first so a refusal never reveals that a role
/// exists (§5.3's ordering).
///
/// The founder is decided first and absolutely (§2.5 step 1, §4.3), so a role
/// change can never lock the founder out (F8).
#[allow(clippy::too_many_arguments)]
pub fn authorize(
    kind: &EventKind,
    guild_id: GuildId,
    founder: AuthorId,
    author: AuthorId,
    roles: &[Role],
    overrides: &[RoleOverride],
    channel: Option<ChannelId>,
    category: Option<ChannelId>,
    facts: &AuthorizeFacts<'_>,
) -> std::result::Result<(), PermissionDenied> {
    // 1. Founder floor. Absolute, non-revocable.
    if author == founder {
        return Ok(());
    }

    let bits = effective_permissions(false, roles, overrides, channel, category);
    let highest = highest_rank(guild_id, roles);
    let deny = |class: &'static str| Err(PermissionDenied::new(class, guild_id, channel));
    let require = |required: u64, class: &'static str| {
        if bits & required == 0 {
            deny(class)
        } else {
            Ok(())
        }
    };
    let moderate = |required: u64, class: &'static str| {
        let Some(target) = facts.target else {
            return deny(class);
        };
        if can_moderate(
            false,
            target.is_founder,
            bits,
            required,
            highest,
            target.highest,
        ) {
            Ok(())
        } else {
            deny(class)
        }
    };

    match kind {
        // Admission events carry their own proof and must not be role-gated:
        // a join is the event that puts its author on the roster. A guild
        // creation is checked structurally against the recorded founder.
        // Self-edits (profile, display-name) and an unknown future tag are
        // likewise not role decisions.
        EventKind::GuildCreated { .. }
        | EventKind::MemberJoined { .. }
        | EventKind::MemberJoinedV2 { .. }
        | EventKind::MemberLeft
        | EventKind::MemberRenamed { .. }
        | EventKind::MemberProfileUpdated { .. }
        | EventKind::MemberProfileUpdatedV2 { .. }
        | EventKind::DirectMessageOpened { .. }
        // A friend event is a self statement about the author's own
        // relationship, like a profile edit. It carries no channel content and
        // must not be role-gated, or a guild with a restrictive `@everyone`
        // could not let its members form relationships.
        | EventKind::FriendRequested { .. }
        | EventKind::FriendResponded { .. }
        | EventKind::Unknown { .. } => Ok(()),

        // Posting, replying, attaching: the send bit (§4.1 bit 1).
        EventKind::Message { .. } | EventKind::MessageV2 { .. } | EventKind::MessageV3 { .. } => {
            require(Permission::SEND_MESSAGES, denied::SEND_MESSAGES)
        }
        // Edit and delete stay author-ownership first, then the send bit. An
        // unsynced target has no ownership answer; the fold ignores it, so the
        // bit is the only durable requirement.
        EventKind::MessageEdited { .. } => {
            if facts.owns_target == Some(false) {
                return deny(denied::EDIT_MESSAGES);
            }
            require(Permission::SEND_MESSAGES, denied::EDIT_MESSAGES)
        }
        EventKind::MessageDeleted { .. } => {
            if facts.owns_target == Some(false) {
                return deny(denied::DELETE_MESSAGES);
            }
            require(Permission::SEND_MESSAGES, denied::DELETE_MESSAGES)
        }
        // Reactions are part of the send bit; `ADD_REACTIONS` is reserved and
        // nothing reads it yet (§4.1).
        EventKind::ReactionAdded { .. } | EventKind::ReactionRemoved { .. } => {
            require(Permission::SEND_MESSAGES, denied::ADD_REACTIONS)
        }
        // A read marker is the author's own row. `VIEW_CHANNEL` gates the
        // affordance only; history itself is not gated (D1, Q1).
        EventKind::ReadUpTo { .. } => require(Permission::VIEW_CHANNEL, denied::MARK_READ),

        // Channel and category management (§4.2's deliberate change).
        EventKind::ChannelCreated { .. }
        | EventKind::ChannelCreatedV2 { .. }
        | EventKind::CategoryCreated { .. }
        | EventKind::ChannelRenamed { .. }
        | EventKind::ChannelMoved { .. } => {
            require(Permission::MANAGE_CHANNELS, denied::MANAGE_CHANNELS)
        }
        // Opening a thread is a send-side act, not channel management: the
        // dedicated `CREATE_THREADS` bit is in `DEFAULT_EVERYONE`, so any
        // member may open one unless a role or channel override denies it.
        // A guild can therefore let people talk in threads without letting
        // them rename or create channels. This is the one gate; the import and
        // local write paths both call it (§5.1).
        EventKind::ChannelCreatedV3 { .. } => {
            require(Permission::CREATE_THREADS, denied::CREATE_THREADS)
        }

        // Role definitions and assignments: MANAGE_ROLES plus the hierarchy
        // rule (`can_manage_role`: strictly below and a permission subset).
        EventKind::RoleCreated {
            role_id,
            position,
            permissions,
            ..
        } => {
            // Re-creating an existing id overwrites that row, so the role as
            // it stood must be manageable too: otherwise a manager could take
            // over a role above their own rank by redefining it low.
            let prior_ok = match facts.prior_role {
                Some(role) => can_manage_role(false, bits, highest, guild_id, role),
                None => true,
            };
            if prior_ok
                && can_manage_definition(
                    false,
                    guild_id,
                    bits,
                    highest,
                    *role_id,
                    *position,
                    *permissions,
                )
            {
                Ok(())
            } else {
                deny(denied::MANAGE_ROLES)
            }
        }
        EventKind::RoleUpdated {
            role_id,
            position,
            permissions,
            ..
        } => {
            // Both the role as it stood (so a manager cannot edit a role above
            // them) and the incoming definition (so they cannot raise it above
            // themselves or add a bit they lack) must be manageable.
            let prior_ok = match facts.prior_role {
                Some(role) => can_manage_role(false, bits, highest, guild_id, role),
                None => true,
            };
            if prior_ok
                && can_manage_definition(
                    false,
                    guild_id,
                    bits,
                    highest,
                    *role_id,
                    *position,
                    *permissions,
                )
            {
                Ok(())
            } else {
                deny(denied::MANAGE_ROLES)
            }
        }
        EventKind::RoleDeleted { .. } => match facts.prior_role {
            Some(role) if can_manage_role(false, bits, highest, guild_id, role) => Ok(()),
            _ => deny(denied::MANAGE_ROLES),
        },
        EventKind::RoleAssigned { .. } | EventKind::RoleRevoked { .. } => match facts.target_role {
            Some(role) if can_manage_role(false, bits, highest, guild_id, role) => Ok(()),
            _ => deny(denied::MANAGE_ROLES),
        },
        // Overrides are a guild-level MANAGE_ROLES right; the role they name is
        // not itself being managed, so the hierarchy rule does not apply.
        EventKind::ChannelOverrideSet { .. } | EventKind::ChannelOverrideCleared { .. } => {
            require(Permission::MANAGE_ROLES, denied::MANAGE_ROLES)
        }

        // Moderation: the action's bit plus a strictly higher rank.
        EventKind::MemberKicked { .. } => moderate(Permission::KICK_MEMBERS, denied::KICK_MEMBERS),
        EventKind::MemberBanned { .. } => moderate(Permission::BAN_MEMBERS, denied::BAN_MEMBERS),
        EventKind::MemberTimedOut { .. } => {
            moderate(Permission::MANAGE_MESSAGES, denied::TIME_MEMBERS_OUT)
        }
        // The fold decides whether a purge applies (stage 5); the gate only
        // requires the same bit that will authorize the fold's predicate.
        EventKind::MessagePurged { .. } => {
            require(Permission::MANAGE_MESSAGES, denied::MANAGE_MESSAGES)
        }

        // Custom emoji and stickers are guild expressions: one bit covers
        // creating and deleting them, matching the roles spec's reserved
        // Phase 2.6 bit. The founder returned above, and an administrator
        // holds every bit, so both are allowed without a special case.
        EventKind::CustomEmojiCreated { .. } | EventKind::CustomEmojiDeleted { .. } => {
            require(Permission::MANAGE_EMOJI, denied::MANAGE_EMOJI)
        }

        // Only the founder may transfer ownership; the founder returned above.
        EventKind::OwnershipTransferred { .. } => deny(denied::TRANSFER_OWNERSHIP),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(id: u8, position: u32, permissions: u64) -> Role {
        Role {
            id: RoleId([id; 16]),
            name: format!("role-{id}"),
            colour: 0,
            position,
            permissions,
            hoist: false,
        }
    }

    fn role_override(role_id: RoleId, target: ChannelId, allow: u64, deny: u64) -> RoleOverride {
        RoleOverride {
            role_id,
            target,
            allow: allow & !deny,
            deny,
        }
    }

    fn sample_channel() -> ChannelId {
        ChannelId([1u8; 16])
    }

    fn sample_category() -> ChannelId {
        ChannelId([2u8; 16])
    }

    fn sample_guild() -> GuildId {
        GuildId([3u8; 32])
    }

    /// **Monotonicity of allow.** Adding a bit to an allow mask can never
    /// remove a bit from the result, at either level.
    #[test]
    fn allow_is_monotone_across_levels() {
        let channel = sample_channel();
        let category = sample_category();
        let granted = role(10, 1, 0);
        let deny = 0b10_1010u64;

        // Category level: fix a category, vary its allow mask.
        for category_allow in 0u64..64 {
            let category_override = role_override(granted.id, category, category_allow, deny);
            let mut previous = [0u64; 64];
            for allow in 0u64..64 {
                let channel_override = role_override(granted.id, channel, allow, 0);
                let bits = effective_permissions(
                    false,
                    std::slice::from_ref(&granted),
                    &[category_override.clone(), channel_override],
                    Some(channel),
                    Some(category),
                );
                previous[allow as usize] = bits;
                for smaller in 0u64..allow {
                    // Only a subset of `allow` is a monotonicity case.
                    if smaller & !allow != 0 {
                        continue;
                    }
                    assert_eq!(
                        previous[smaller as usize] & !bits,
                        0,
                        "adding allowed bits {smaller:b} -> {allow:b} must not remove any"
                    );
                }
            }
        }

        // Base level: role permissions are a union, so a role with more bits
        // never yields fewer.
        let one = role(11, 1, Permission::VIEW_CHANNEL);
        let two = role(12, 1, Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES);
        let without = effective_permissions(false, &[one], &[], None, None);
        let with = effective_permissions(false, &[two], &[], None, None);
        assert_eq!(without & !with, 0);
    }

    /// **Deny dominance.** Inside one level deny is applied after allow, so a
    /// denied bit is absent. The channel level runs after the category level
    /// and can re-allow a category deny, which is the specificity rule.
    #[test]
    fn deny_wins_within_a_level_and_channel_can_re_allow() {
        let channel = sample_channel();
        let category = sample_category();
        let allow_role = role(20, 5, Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES);
        let deny_role = role(21, 4, 0);
        let overrides = vec![
            role_override(
                allow_role.id,
                channel,
                Permission::VIEW_CHANNEL | Permission::SEND_MESSAGES,
                0,
            ),
            role_override(deny_role.id, channel, 0, Permission::SEND_MESSAGES),
        ];
        let bits = effective_permissions(
            false,
            &[allow_role.clone(), deny_role.clone()],
            &overrides,
            Some(channel),
            None,
        );
        assert_eq!(bits & Permission::SEND_MESSAGES, 0, "deny wins in a level");
        assert_ne!(bits & Permission::VIEW_CHANNEL, 0, "other allow survives");

        // A bit in both masks of the same override is a deny.
        let both = role_override(
            allow_role.id,
            channel,
            Permission::MANAGE_MESSAGES,
            Permission::MANAGE_MESSAGES,
        );
        let bits = effective_permissions(
            false,
            std::slice::from_ref(&allow_role),
            &[both],
            Some(channel),
            None,
        );
        assert_eq!(bits & Permission::MANAGE_MESSAGES, 0);

        // Category deny, channel allow: the more specific level re-allows.
        let category_deny = role_override(allow_role.id, category, 0, Permission::SEND_MESSAGES);
        let channel_allow = role_override(allow_role.id, channel, Permission::SEND_MESSAGES, 0);
        let bits = effective_permissions(
            false,
            std::slice::from_ref(&allow_role),
            &[category_deny, channel_allow],
            Some(channel),
            Some(category),
        );
        assert_ne!(
            bits & Permission::SEND_MESSAGES,
            0,
            "the channel level is more specific than the category level"
        );
    }

    /// **Administrator bypass.** `ADMINISTRATOR` returns every bit and ignores
    /// every override, including a deny on the administrator bit itself.
    #[test]
    fn administrator_ignores_overrides() {
        let channel = sample_channel();
        let category = sample_category();
        let admin = role(30, 1, Permission::ADMINISTRATOR);
        let other = role(31, 2, Permission::VIEW_CHANNEL);
        let overrides = vec![
            role_override(admin.id, channel, 0, Permission::KNOWN_MASK),
            role_override(other.id, category, 0, Permission::KNOWN_MASK),
        ];
        assert_eq!(
            effective_permissions(
                false,
                &[admin.clone(), other],
                &overrides,
                Some(channel),
                Some(category)
            ),
            u64::MAX
        );
    }

    /// **Founder floor.** The founder has every bit before any role or
    /// override is read.
    #[test]
    fn the_founder_has_every_permission() {
        let channel = sample_channel();
        let category = sample_category();
        let overrides = vec![role_override(
            RoleId([40u8; 16]),
            channel,
            0,
            Permission::KNOWN_MASK,
        )];
        assert_eq!(
            effective_permissions(true, &[], &overrides, Some(channel), Some(category)),
            u64::MAX
        );
        assert_eq!(
            effective_permissions(true, &[], &overrides, None, None),
            u64::MAX
        );
    }

    /// `can_manage_role` refuses equal rank and refuses a target holding a bit
    /// the actor does not.
    #[test]
    fn can_manage_role_requires_strict_rank_and_a_permission_subset() {
        let guild = sample_guild();
        let actor = role(50, 10, Permission::VIEW_CHANNEL | Permission::MANAGE_ROLES);
        let actor_rank = Some(Rank::of(&actor));

        // Same position and same id: equal rank, refused.
        assert!(!can_manage_role(
            false,
            actor.permissions,
            actor_rank,
            guild,
            &actor
        ));

        // Same position, greater id: the target outranks the actor.
        let above = role(51, 10, Permission::VIEW_CHANNEL);
        assert!(!can_manage_role(
            false,
            actor.permissions,
            actor_rank,
            guild,
            &above
        ));

        // Strictly below and a permission subset: allowed.
        let below = role(49, 9, Permission::VIEW_CHANNEL);
        assert!(can_manage_role(
            false,
            actor.permissions,
            actor_rank,
            guild,
            &below
        ));

        // Strictly below but carries a bit the actor lacks: refused.
        let escalation = role(48, 9, Permission::BAN_MEMBERS);
        assert!(!can_manage_role(
            false,
            actor.permissions,
            actor_rank,
            guild,
            &escalation
        ));

        // Without MANAGE_ROLES nothing is manageable.
        assert!(!can_manage_role(
            false,
            Permission::VIEW_CHANNEL,
            actor_rank,
            guild,
            &below
        ));

        // The founder is exempt from both conditions.
        assert!(can_manage_role(true, 0, None, guild, &escalation));
    }

    /// `can_moderate` needs the action's bit and a strictly higher rank, and
    /// never lets anyone act on the founder.
    #[test]
    fn can_moderate_requires_a_bit_and_a_higher_rank() {
        let guild = sample_guild();
        let actor = role(60, 10, Permission::KICK_MEMBERS);
        let target = role(61, 5, 0);
        let actor_rank = Some(Rank::of(&actor));
        let target_rank = Some(Rank::of(&target));

        assert!(can_moderate(
            false,
            false,
            actor.permissions,
            Permission::KICK_MEMBERS,
            actor_rank,
            target_rank
        ));
        // Missing bit.
        assert!(!can_moderate(
            false,
            false,
            actor.permissions,
            Permission::BAN_MEMBERS,
            actor_rank,
            target_rank
        ));
        // Equal rank.
        assert!(!can_moderate(
            false,
            false,
            actor.permissions,
            Permission::KICK_MEMBERS,
            actor_rank,
            actor_rank
        ));
        // The target is the founder.
        assert!(!can_moderate(
            false,
            true,
            actor.permissions,
            Permission::KICK_MEMBERS,
            actor_rank,
            target_rank
        ));
        // The actor is the founder.
        assert!(can_moderate(true, false, 0, 0, None, target_rank));
        // No role means no rank: an unranked actor cannot moderate anyone.
        assert!(!can_moderate(
            false,
            false,
            actor.permissions,
            Permission::KICK_MEMBERS,
            None,
            target_rank
        ));
        // A roleless target ranks below every real role.
        assert!(can_moderate(
            false,
            false,
            actor.permissions,
            Permission::KICK_MEMBERS,
            actor_rank,
            None
        ));
        let _ = guild;
    }

    #[test]
    fn everyone_role_id_is_deterministic_and_guild_scoped() {
        let first = everyone_role_id(sample_guild());
        assert_eq!(first, everyone_role_id(sample_guild()));
        let other = everyone_role_id(GuildId([4u8; 32]));
        assert_ne!(first, other);
    }

    #[test]
    fn unknown_permission_bits_are_rejected_on_write() {
        assert!(!Permission::has_unknown_bits(Permission::KNOWN_MASK));
        assert!(!Permission::has_unknown_bits(Permission::MANAGE_PEERS));
        assert!(Permission::has_unknown_bits(1 << 19));
        assert!(Permission::has_unknown_bits(u64::MAX));
    }

    #[test]
    fn default_everyone_excludes_channel_management() {
        assert_eq!(DEFAULT_EVERYONE & Permission::MANAGE_CHANNELS, 0);
        assert_ne!(DEFAULT_EVERYONE & Permission::CREATE_INVITE, 0);
    }

    #[test]
    fn highest_rank_excludes_everyone() {
        let guild = sample_guild();
        let everyone = Role {
            id: everyone_role_id(guild),
            name: "@everyone".to_string(),
            colour: 0,
            position: u32::MAX,
            permissions: DEFAULT_EVERYONE,
            hoist: false,
        };
        assert_eq!(highest_rank(guild, std::slice::from_ref(&everyone)), None);
        let real = role(70, 3, 0);
        assert_eq!(
            highest_rank(guild, &[everyone, real.clone()]),
            Some(Rank::of(&real))
        );
    }

    fn everyone_role(guild: GuildId, permissions: u64) -> Role {
        Role {
            id: everyone_role_id(guild),
            name: "@everyone".to_string(),
            colour: 0,
            position: 0,
            permissions,
            hoist: false,
        }
    }

    fn message() -> EventKind {
        EventKind::Message {
            body: "hello".to_string(),
        }
    }

    /// A friend event is a self statement, not a channel action: it is allowed
    /// even when the guild grants no bits at all.
    #[test]
    fn friend_events_are_not_role_gated() {
        let guild = sample_guild();
        let founder = AuthorId([1u8; 32]);
        let author = AuthorId([2u8; 32]);
        let peer = AuthorId([3u8; 32]);
        let overrides: [RoleOverride; 0] = [];
        for kind in [
            EventKind::FriendRequested { peer },
            EventKind::FriendResponded {
                peer,
                accepted: true,
            },
        ] {
            assert!(
                authorize(
                    &kind,
                    guild,
                    founder,
                    author,
                    &[],
                    &overrides,
                    None,
                    None,
                    &AuthorizeFacts::default(),
                )
                .is_ok(),
                "{kind:?} must not need a permission bit"
            );
        }
    }

    /// The send bit is what a message needs; the founder floor and the
    /// administrator bypass both return `u64::MAX`.
    #[test]
    fn a_message_needs_the_send_bit_and_administrators_bypass_it() {
        let guild = sample_guild();
        let founder = AuthorId([1u8; 32]);
        let author = AuthorId([2u8; 32]);
        let no_send = everyone_role(guild, DEFAULT_EVERYONE & !Permission::SEND_MESSAGES);
        let overrides: [RoleOverride; 0] = [];

        let denied = authorize(
            &message(),
            guild,
            founder,
            author,
            std::slice::from_ref(&no_send),
            &overrides,
            Some(sample_channel()),
            None,
            &AuthorizeFacts::default(),
        )
        .expect_err("a member without the send bit is refused");
        assert_eq!(denied.class, denied::SEND_MESSAGES);
        assert!(
            denied
                .to_string()
                .starts_with("permission denied: send messages")
        );
        assert!(denied.to_string().contains(&guild.to_string()));

        assert!(
            authorize(
                &message(),
                guild,
                founder,
                founder,
                std::slice::from_ref(&no_send),
                &overrides,
                Some(sample_channel()),
                None,
                &AuthorizeFacts::default(),
            )
            .is_ok(),
            "the founder is never gated"
        );

        let admin = role(71, 1, Permission::ADMINISTRATOR);
        assert!(
            authorize(
                &message(),
                guild,
                founder,
                author,
                &[no_send, admin],
                &overrides,
                Some(sample_channel()),
                None,
                &AuthorizeFacts::default(),
            )
            .is_ok(),
            "ADMINISTRATOR ignores the base bits and overrides"
        );
    }

    /// `can_manage_definition` is the event-side form of `can_manage_role`:
    /// strictly below and a permission subset.
    #[test]
    fn a_role_definition_must_be_below_the_actor_and_a_subset_of_their_bits() {
        let guild = sample_guild();
        let bits = Permission::MANAGE_ROLES | Permission::SEND_MESSAGES;
        let actor = Some(Rank::of(&role(72, 5, bits)));

        assert!(can_manage_definition(
            false,
            guild,
            bits,
            actor,
            RoleId([73u8; 16]),
            4,
            Permission::SEND_MESSAGES,
        ));
        assert!(
            !can_manage_definition(
                false,
                guild,
                bits,
                actor,
                RoleId([74u8; 16]),
                5,
                Permission::SEND_MESSAGES,
            ),
            "a role at the actor's own rank is refused"
        );
        assert!(
            !can_manage_definition(
                false,
                guild,
                bits,
                actor,
                RoleId([75u8; 16]),
                4,
                Permission::BAN_MEMBERS,
            ),
            "a bit the actor does not hold cannot be granted"
        );
        assert!(
            !can_manage_definition(false, guild, bits, actor, everyone_role_id(guild), 1, 0,),
            "@everyone is never a manageable definition"
        );
    }

    fn emoji_created() -> EventKind {
        EventKind::CustomEmojiCreated {
            name: "party".to_string(),
            image: crate::attachment::AttachmentId([1u8; 32]),
            animated: false,
            kind: crate::model::EmojiKind::Emoji,
        }
    }

    /// Creating or deleting an emoji requires `MANAGE_EXPRESSIONS` (bit 14);
    /// a plain member is refused with a stable class, the founder is allowed,
    /// and an administrator bypasses the check.
    #[test]
    fn custom_emoji_needs_manage_expressions_without_leaking_the_denial() {
        let guild = sample_guild();
        let founder = AuthorId([1u8; 32]);
        let author = AuthorId([2u8; 32]);
        let without_bit = everyone_role(guild, DEFAULT_EVERYONE & !Permission::MANAGE_EMOJI);
        let overrides: [RoleOverride; 0] = [];

        let denied = authorize(
            &emoji_created(),
            guild,
            founder,
            author,
            std::slice::from_ref(&without_bit),
            &overrides,
            None,
            None,
            &AuthorizeFacts::default(),
        )
        .expect_err("a member without the bit is refused");
        assert_eq!(denied.class, denied::MANAGE_EMOJI);
        assert_eq!(
            denied.to_string(),
            format!("permission denied: manage emoji (commune {guild})")
        );

        // Deleting is the same right.
        let deleted = EventKind::CustomEmojiDeleted {
            name: "party".to_string(),
        };
        assert_eq!(
            authorize(
                &deleted,
                guild,
                founder,
                author,
                std::slice::from_ref(&without_bit),
                &overrides,
                None,
                None,
                &AuthorizeFacts::default(),
            )
            .expect_err("delete follows the same bit")
            .class,
            denied::MANAGE_EMOJI
        );

        // The founder floor allows it.
        assert!(
            authorize(
                &emoji_created(),
                guild,
                founder,
                founder,
                std::slice::from_ref(&without_bit),
                &overrides,
                None,
                None,
                &AuthorizeFacts::default(),
            )
            .is_ok()
        );

        // So does the reserved bit granted through @everyone.
        let with_bit = everyone_role(guild, DEFAULT_EVERYONE | Permission::MANAGE_EXPRESSIONS);
        assert!(
            authorize(
                &emoji_created(),
                guild,
                founder,
                author,
                std::slice::from_ref(&with_bit),
                &overrides,
                None,
                None,
                &AuthorizeFacts::default(),
            )
            .is_ok()
        );
    }

    #[test]
    fn manage_expressions_is_the_documented_reserved_bit() {
        assert_eq!(Permission::MANAGE_EXPRESSIONS, 1 << 14);
        assert_eq!(Permission::MANAGE_EXPRESSIONS, Permission::MANAGE_EMOJI);
        assert!(!Permission::has_unknown_bits(
            Permission::MANAGE_EXPRESSIONS
        ));
    }
}
