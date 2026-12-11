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

use crate::model::{ChannelId, GuildId, RoleId};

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
    /// Reserved for Phase 2.5.
    pub const CREATE_THREADS: u64 = 1 << 13;
    /// Reserved for Phase 2.6.
    pub const MANAGE_EMOJI: u64 = 1 << 14;
    /// Reserved for the plugin lane.
    pub const MANAGE_PLUGINS: u64 = 1 << 15;
    /// Reserved: files are allowed today.
    pub const ATTACH_FILES: u64 = 1 << 16;
    /// Reserved: reactions are allowed today.
    pub const ADD_REACTIONS: u64 = 1 << 17;

    /// Every bit this release defines. Bit 18 is deliberately absent (Discord
    /// parity only) and bits 19-63 are future.
    pub const KNOWN_MASK: u64 = (1 << 18) - 1;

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
/// Roles one guild may define (§3.5).
pub const MAX_ROLES_PER_GUILD: usize = 250;
/// Highest role position a role may carry (§2.2).
pub const MAX_ROLE_POSITION: u32 = 999;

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
    if is_founder {
        return true;
    }
    if actor_bits & Permission::MANAGE_ROLES == 0 {
        return false;
    }
    if target.id == everyone_role_id(guild_id) {
        // `@everyone` is derived and implicit; it is not a manageable row.
        return false;
    }
    let Some(actor_rank) = actor_highest else {
        return false;
    };
    let target_rank = Rank::of(target);
    // Strictly below: equal rank and a higher target are both refused.
    target_rank < actor_rank && target.permissions & !actor_bits == 0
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
        // A member with no roles has no rank and cannot moderate anyone.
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
        // No role means no rank.
        assert!(!can_moderate(
            false,
            false,
            actor.permissions,
            Permission::KICK_MEMBERS,
            None,
            target_rank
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
        assert!(Permission::has_unknown_bits(1 << 18));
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
}
