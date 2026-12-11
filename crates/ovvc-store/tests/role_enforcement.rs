//! Stage 3 enforcement-gate coverage.
//!
//! Each test builds a real on-disk `Store`, a real founder and real member
//! identities, and drives both write paths: `import_event` for events that
//! arrive from a peer and the ordinary local store methods for events this
//! daemon signs. The assertions are on the stable refusal strings, because the
//! CLI and the network layer print them verbatim.

use ovvc_core::{
    DEFAULT_EVERYONE, EVENT_VERSION, EventBody, EventKind, GuildId, Identity, Permission, RoleId,
    SignedEvent, Storage, SyncCursor, now_unix,
};
use ovvc_store::Store;
use tempfile::TempDir;

struct Lab {
    _dir: TempDir,
    store: Store,
    alice: Identity,
    bob: Identity,
    carol: Identity,
    dave: Identity,
    erin: Identity,
    guild: GuildId,
    general: ovvc_core::ChannelId,
}

impl Lab {
    /// A guild with five members, a frozen roster and no role events.
    ///
    /// The joins happen before `adopt_roster`, so every member is admitted by
    /// the same legacy path an upgraded guild uses.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = Identity::from_seed([61u8; 32]);
        let bob = Identity::from_seed([62u8; 32]);
        let carol = Identity::from_seed([63u8; 32]);
        let dave = Identity::from_seed([64u8; 32]);
        let erin = Identity::from_seed([65u8; 32]);
        let created = store.create_guild("role-enforcement", &alice).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;
        for (identity, name) in [
            (&bob, "bob"),
            (&carol, "carol"),
            (&dave, "dave"),
            (&erin, "erin"),
        ] {
            store.append_member_joined(guild, name, identity).unwrap();
        }
        store.adopt_roster(guild, &alice).unwrap();
        Self {
            _dir: dir,
            store,
            alice,
            bob,
            carol,
            dave,
            erin,
            guild,
            general,
        }
    }

    /// The next event in `identity`'s chain, signed and ready to import.
    fn next_event(
        &self,
        identity: &Identity,
        channel_id: Option<ovvc_core::ChannelId>,
        kind: EventKind,
    ) -> SignedEvent {
        let events = self
            .store
            .events_after(self.guild, SyncCursor::start(), 10_000, usize::MAX)
            .unwrap()
            .events;
        let last = events
            .iter()
            .rev()
            .find(|event| event.body.author == identity.author_id());
        let (seq, prev) = match last {
            Some(event) => (event.body.seq + 1, Some(event.id().unwrap())),
            None => (0, None),
        };
        let lamport = self.store.guild_lamport(self.guild).unwrap() + 1;
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: self.guild,
                channel_id,
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: now_unix(),
                prev,
                kind,
            })
            .unwrap()
    }

    fn import(&mut self, event: SignedEvent) -> Result<(), String> {
        self.store
            .import_event(event)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// A founder-signed event, imported under the founder floor.
    fn as_founder(&mut self, kind: EventKind) {
        let event = self.next_event(&self.alice, None, kind);
        self.import(event).unwrap();
    }

    fn everyone_permissions(&mut self, permissions: u64) {
        self.as_founder(EventKind::RoleUpdated {
            role_id: ovvc_core::everyone_role_id(self.guild),
            name: "@everyone".to_string(),
            colour: 0,
            position: 0,
            permissions,
            hoist: false,
        });
    }

    fn define_role(&mut self, id: RoleId, name: &str, position: u32, permissions: u64) {
        self.as_founder(EventKind::RoleCreated {
            role_id: id,
            name: name.to_string(),
            colour: 0,
            position,
            permissions,
            hoist: false,
        });
    }

    fn assign(&mut self, role_id: RoleId, target: ovvc_core::AuthorId) {
        self.as_founder(EventKind::RoleAssigned { role_id, target });
    }
}

fn is_permission_denied(error: &str, class: &str) -> bool {
    error.contains(&format!("permission denied: {class}"))
}

/// A guild whose `@everyone` lost the send bit refuses a member's message on
/// both write paths. An administrator bypasses the missing bit, and the
/// founder is never gated.
#[test]
fn a_member_without_the_send_bit_cannot_send_but_an_admin_and_the_founder_can() {
    let mut lab = Lab::new();
    lab.everyone_permissions(DEFAULT_EVERYONE & !Permission::SEND_MESSAGES);
    let admin = RoleId([1u8; 16]);
    lab.define_role(admin, "admin", 10, Permission::ADMINISTRATOR);
    lab.assign(admin, lab.carol.author_id());

    // Local write path.
    let error = lab
        .store
        .post_message(lab.guild, lab.general, "hi", &lab.bob)
        .unwrap_err()
        .to_string();
    assert!(
        is_permission_denied(&error, "send messages"),
        "unexpected error: {error}"
    );
    assert!(error.contains(&lab.guild.to_string()), "{error}");

    // Import path: the same message signed by bob is refused at its position.
    let message = lab.next_event(
        &lab.bob,
        Some(lab.general),
        EventKind::Message {
            body: "hi".to_string(),
        },
    );
    let error = lab.import(message).unwrap_err();
    assert!(
        is_permission_denied(&error, "send messages"),
        "unexpected error: {error}"
    );

    lab.store
        .post_message(lab.guild, lab.general, "founder", &lab.alice)
        .unwrap();
    lab.store
        .post_message(lab.guild, lab.general, "admin", &lab.carol)
        .unwrap();
}

/// `MANAGE_ROLES` is not enough: a role must rank strictly below the actor and
/// may not carry a bit the actor lacks (spec D5).
#[test]
fn a_role_manager_cannot_escalate_rank_or_permission() {
    let mut lab = Lab::new();
    let moderator = RoleId([2u8; 16]);
    lab.define_role(moderator, "mod", 5, Permission::MANAGE_ROLES);
    lab.assign(moderator, lab.bob.author_id());

    // A role at the actor's own rank.
    let equal = lab.next_event(
        &lab.bob,
        None,
        EventKind::RoleCreated {
            role_id: RoleId([3u8; 16]),
            name: "equal".to_string(),
            colour: 0,
            position: 5,
            permissions: Permission::SEND_MESSAGES,
            hoist: false,
        },
    );
    let error = lab.import(equal).unwrap_err();
    assert!(
        is_permission_denied(&error, "manage roles"),
        "unexpected error: {error}"
    );

    // A lower role that grants a bit the actor does not hold.
    let escalated = lab.next_event(
        &lab.bob,
        None,
        EventKind::RoleCreated {
            role_id: RoleId([4u8; 16]),
            name: "escalated".to_string(),
            colour: 0,
            position: 4,
            permissions: Permission::BAN_MEMBERS,
            hoist: false,
        },
    );
    let error = lab.import(escalated).unwrap_err();
    assert!(
        is_permission_denied(&error, "manage roles"),
        "unexpected error: {error}"
    );

    // Assigning a founder-created role above bob's rank.
    let high = RoleId([5u8; 16]);
    lab.define_role(high, "high", 9, Permission::SEND_MESSAGES);
    // Re-creating that id low would overwrite the row: the role as it stood
    // must be manageable, which it is not.
    let takeover = lab.next_event(
        &lab.bob,
        None,
        EventKind::RoleCreated {
            role_id: high,
            name: "taken-over".to_string(),
            colour: 0,
            position: 1,
            permissions: Permission::SEND_MESSAGES,
            hoist: false,
        },
    );
    let error = lab.import(takeover).unwrap_err();
    assert!(
        is_permission_denied(&error, "manage roles"),
        "unexpected error: {error}"
    );
    let assign = lab.next_event(
        &lab.bob,
        None,
        EventKind::RoleAssigned {
            role_id: high,
            target: lab.bob.author_id(),
        },
    );
    let error = lab.import(assign).unwrap_err();
    assert!(
        is_permission_denied(&error, "manage roles"),
        "unexpected error: {error}"
    );

    // The anti-escalation rule is not "refuse everything": a lower role made
    // of bits bob holds is accepted.
    let lower = lab.next_event(
        &lab.bob,
        None,
        EventKind::RoleCreated {
            role_id: RoleId([6u8; 16]),
            name: "lower".to_string(),
            colour: 0,
            position: 4,
            permissions: Permission::SEND_MESSAGES,
            hoist: false,
        },
    );
    lab.import(lower).unwrap();
}

/// A moderator may kick a lower-ranked member and may not kick an equal or
/// higher one; the founder is protected from everyone.
#[test]
fn a_moderator_can_kick_below_their_rank_only() {
    let mut lab = Lab::new();
    let moderator = RoleId([7u8; 16]);
    let lead = RoleId([8u8; 16]);
    let junior = RoleId([9u8; 16]);
    lab.define_role(moderator, "mod", 5, Permission::KICK_MEMBERS);
    lab.define_role(lead, "lead", 6, Permission::KICK_MEMBERS);
    lab.define_role(junior, "junior", 1, Permission::SEND_MESSAGES);
    lab.assign(moderator, lab.bob.author_id());
    lab.assign(lead, lab.carol.author_id());
    lab.assign(junior, lab.dave.author_id());
    // Erin holds the same role as bob, so their ranks are exactly equal.
    lab.assign(moderator, lab.erin.author_id());

    let kick = |lab: &Lab, target: ovvc_core::AuthorId| {
        lab.next_event(
            &lab.bob,
            None,
            EventKind::MemberKicked {
                target,
                reason: "spam".to_string(),
            },
        )
    };

    let allowed = kick(&lab, lab.dave.author_id());
    lab.import(allowed).unwrap();

    let higher = kick(&lab, lab.carol.author_id());
    let error = lab.import(higher).unwrap_err();
    assert!(
        is_permission_denied(&error, "kick members"),
        "unexpected error: {error}"
    );

    let equal = kick(&lab, lab.erin.author_id());
    let error = lab.import(equal).unwrap_err();
    assert!(
        is_permission_denied(&error, "kick members"),
        "unexpected error: {error}"
    );

    let founder = kick(&lab, lab.alice.author_id());
    let error = lab.import(founder).unwrap_err();
    assert!(
        is_permission_denied(&error, "kick members"),
        "unexpected error: {error}"
    );
}

/// Renaming a channel now requires `MANAGE_CHANNELS` (spec §4.2).
#[test]
fn a_channel_rename_needs_manage_channels() {
    let mut lab = Lab::new();

    let error = lab
        .store
        .rename_channel(lab.guild, lab.general, "renamed", &lab.bob)
        .unwrap_err()
        .to_string();
    assert!(
        is_permission_denied(&error, "manage channels"),
        "unexpected error: {error}"
    );

    let manager = RoleId([10u8; 16]);
    lab.define_role(manager, "channel-manager", 2, Permission::MANAGE_CHANNELS);
    lab.assign(manager, lab.bob.author_id());

    lab.store
        .rename_channel(lab.guild, lab.general, "renamed", &lab.bob)
        .unwrap();
}

/// F7: the local write path now meets the same authorization bar as an
/// import. Before the shared gate existed, `append_new_event` signed this.
#[test]
fn a_local_write_by_a_non_member_is_refused() {
    let mut lab = Lab::new();
    let stranger = Identity::from_seed([66u8; 32]);

    let error = lab
        .store
        .post_message(lab.guild, lab.general, "intruder", &stranger)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("author not on the roster"),
        "unexpected error: {error}"
    );

    // The same identity's imported message is refused by the membership half
    // of the import gate, with the same stable text.
    let message = lab.next_event(
        &stranger,
        Some(lab.general),
        EventKind::Message {
            body: "intruder".to_string(),
        },
    );
    let error = lab.import(message).unwrap_err();
    assert!(
        error.contains("author not on the roster"),
        "unexpected error: {error}"
    );
}

/// A guild with no role events keeps every default operation its members can
/// do today, except channel management, which §4.2 deliberately removes.
#[test]
fn a_legacy_guild_keeps_every_default_operation() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let alice = Identity::from_seed([67u8; 32]);
    let bob = Identity::from_seed([68u8; 32]);
    let created = store.create_guild("legacy", &alice).unwrap();
    let guild = created.guild.id;
    let general = created.general.id;
    store.append_member_joined(guild, "bob", &bob).unwrap();
    assert!(!store.roster_established(guild).unwrap());

    let message = store.post_message(guild, general, "hello", &bob).unwrap();
    store
        .edit_message(guild, message.id().unwrap(), "edited", &bob)
        .unwrap();
    store
        .delete_message(guild, message.id().unwrap(), &bob)
        .unwrap();
    store
        .add_reaction(guild, message.id().unwrap(), ":ok:", &bob)
        .unwrap();
    store
        .remove_reaction(guild, message.id().unwrap(), ":ok:", &bob)
        .unwrap();
    store
        .mark_read(guild, general, message.id().unwrap(), &bob)
        .unwrap();
    store
        .set_profile(guild, &bob, "about", "they", &[], None)
        .unwrap();

    // Deliberate behaviour change: `@everyone` has no MANAGE_CHANNELS.
    let error = store
        .rename_channel(guild, general, "renamed", &bob)
        .unwrap_err()
        .to_string();
    assert!(
        is_permission_denied(&error, "manage channels"),
        "unexpected error: {error}"
    );
}

/// The founder floor is absolute: no role event can strip it (§4.3, F8).
#[test]
fn the_founder_can_always_do_everything() {
    let mut lab = Lab::new();
    // Remove every base bit, so nothing the founder does can come from
    // `@everyone`.
    lab.everyone_permissions(0);

    lab.store
        .post_message(lab.guild, lab.general, "still here", &lab.alice)
        .unwrap();
    lab.store
        .rename_channel(lab.guild, lab.general, "renamed", &lab.alice)
        .unwrap();
    let created = lab
        .store
        .create_channel(lab.guild, "new", &lab.alice)
        .unwrap();
    lab.store
        .move_channel(lab.guild, created.id, None, &lab.alice)
        .unwrap();
    let role = RoleId([11u8; 16]);
    lab.define_role(role, "founder-made", 10, Permission::ADMINISTRATOR);
    lab.assign(role, lab.bob.author_id());
    lab.as_founder(EventKind::ChannelOverrideSet {
        role_id: role,
        target: lab.general,
        allow: Permission::SEND_MESSAGES,
        deny: 0,
    });
    // The founder may act on their own highest role and on every member.
    lab.as_founder(EventKind::RoleDeleted { role_id: role });
    let kick = lab.next_event(
        &lab.alice,
        None,
        EventKind::MemberKicked {
            target: lab.dave.author_id(),
            reason: "test".to_string(),
        },
    );
    lab.import(kick).unwrap();
}

/// Q1/D1: `VIEW_CHANNEL` is presentation-only. A member who cannot see a
/// channel in the UI can still sync it and post to it, because `Sync` and
/// delivery are not role-gated on a bit that cannot hide history.
#[test]
fn view_channel_does_not_block_sync_or_delivery() {
    let mut lab = Lab::new();
    lab.as_founder(EventKind::ChannelOverrideSet {
        role_id: ovvc_core::everyone_role_id(lab.guild),
        target: lab.general,
        allow: 0,
        deny: Permission::VIEW_CHANNEL,
    });

    let bits = lab
        .store
        .permissions_at(lab.guild, lab.bob.author_id(), Some(lab.general))
        .unwrap();
    assert_eq!(
        bits & Permission::VIEW_CHANNEL,
        0,
        "the member cannot see the channel in the UI"
    );

    // The member may still post (SEND_MESSAGES is untouched) and the sync read
    // path (`events_after`, what `Sync` serves) still returns the history.
    let message = lab
        .store
        .post_message(lab.guild, lab.general, "hidden but delivered", &lab.bob)
        .unwrap();
    let page = lab
        .store
        .events_after(lab.guild, SyncCursor::start(), 1_000, usize::MAX)
        .unwrap();
    assert!(
        page.events
            .iter()
            .any(|event| event.id().unwrap() == message.id().unwrap()),
        "Sync must not be gated by VIEW_CHANNEL in v1"
    );
}
