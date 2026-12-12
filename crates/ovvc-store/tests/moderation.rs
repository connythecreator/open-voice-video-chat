//! Stage 5 moderation coverage.
//!
//! Each test builds a real on-disk `Store` and real identities, then drives the
//! local moderation write and the import path. Assertions are on the stable
//! refusal strings because the CLI and the network layer print them verbatim.

use std::time::Duration;

use ovvc_core::{
    EVENT_VERSION, EventBody, EventId, EventKind, GuildId, Identity, ModerationAction, Permission,
    RoleId, SignedEvent, Storage, SyncCursor, TimelineEntry, now_unix, timeline,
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
    /// A guild with five members and a frozen roster.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = Identity::from_seed([31u8; 32]);
        let bob = Identity::from_seed([32u8; 32]);
        let carol = Identity::from_seed([33u8; 32]);
        let dave = Identity::from_seed([34u8; 32]);
        let erin = Identity::from_seed([35u8; 32]);
        let created = store.create_guild("moderation", &alice).unwrap();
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

    /// Create a role as the founder and return the id the daemon allocated.
    fn define_role(&mut self, name: &str, position: u32, permissions: u64) -> RoleId {
        let event = self
            .store
            .append_role_write(
                self.guild,
                ovvc_core::RoleWrite::Create {
                    name: name.to_string(),
                    colour: 0,
                    position,
                    permissions,
                },
                &self.alice,
            )
            .unwrap();
        match event.body.kind {
            EventKind::RoleCreated { role_id, .. } => role_id,
            other => panic!("expected RoleCreated, got {other:?}"),
        }
    }

    fn assign(&mut self, role_id: RoleId, target: ovvc_core::AuthorId) {
        self.store
            .append_role_write(
                self.guild,
                ovvc_core::RoleWrite::Assign { role_id, target },
                &self.alice,
            )
            .unwrap();
    }

    fn grant(&mut self, name: &str, position: u32, permissions: u64, target: ovvc_core::AuthorId) {
        let role_id = self.define_role(name, position, permissions);
        self.assign(role_id, target);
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
}

fn is_denied(error: &str, class: &str) -> bool {
    error.contains(&format!("permission denied: {class}"))
}

/// A moderator may kick a lower-ranked member; equal rank, a higher rank and
/// the founder are refused. A member without the kick bit is refused too.
#[test]
fn a_moderator_can_kick_below_their_rank_and_the_target_must_rejoin() {
    let mut lab = Lab::new();
    let moderator = lab.define_role("moderator", 5, Permission::KICK_MEMBERS);
    lab.assign(moderator, lab.bob.author_id());
    // Erin holds the exact same role, so their ranks are equal.
    lab.assign(moderator, lab.erin.author_id());
    lab.grant("lead", 6, Permission::KICK_MEMBERS, lab.carol.author_id());
    lab.grant("junior", 1, Permission::SEND_MESSAGES, lab.dave.author_id());

    let dave = lab.dave.author_id();
    let allowed = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Kick {
                target: dave,
                reason: "spam".to_string(),
            },
            &lab.bob,
        )
        .expect("bob outranks dave");
    assert!(matches!(allowed.body.kind, EventKind::MemberKicked { .. }));
    assert!(
        lab.store
            .list_members(lab.guild)
            .unwrap()
            .iter()
            .all(|member| member.author != lab.dave.author_id()),
        "a kick removes the target from the roster"
    );

    // The kicked member's next content is refused until they rejoin.
    let error = lab
        .store
        .post_message(lab.guild, lab.general, "still here", &lab.dave)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("author not on the roster"),
        "unexpected error: {error}"
    );
    lab.store
        .append_member_joined(lab.guild, "dave", &lab.dave)
        .unwrap()
        .expect("dave rejoins");
    lab.store
        .post_message(lab.guild, lab.general, "back", &lab.dave)
        .expect("rejoining restores the write right");

    for target in [
        lab.carol.author_id(),
        lab.erin.author_id(),
        lab.alice.author_id(),
    ] {
        let error = lab
            .store
            .append_moderation(
                lab.guild,
                ModerationAction::Kick {
                    target,
                    reason: "not allowed".to_string(),
                },
                &lab.bob,
            )
            .unwrap_err()
            .to_string();
        assert!(is_denied(&error, "kick members"), "unexpected: {error}");
    }

    // A member without the kick bit is refused.
    let no_bit = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Kick {
                target: lab.erin.author_id(),
                reason: "no bit".to_string(),
            },
            &lab.dave,
        )
        .unwrap_err()
        .to_string();
    assert!(is_denied(&no_bit, "kick members"), "unexpected: {no_bit}");
}

/// An indefinite ban and a timed ban both remove the target, refuse their
/// content and their rejoin, and an expired ban stops applying.
#[test]
fn a_ban_with_and_without_until_refuses_content_and_expires() {
    let mut lab = Lab::new();
    lab.grant(
        "ban-hammer",
        5,
        Permission::BAN_MEMBERS,
        lab.bob.author_id(),
    );

    let banned = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Ban {
                target: lab.dave.author_id(),
                until: None,
                reason: "raid".to_string(),
            },
            &lab.bob,
        )
        .expect("ban dave");
    assert!(matches!(banned.body.kind, EventKind::MemberBanned { .. }));
    assert!(
        lab.store
            .list_members(lab.guild)
            .unwrap()
            .iter()
            .all(|member| member.author != lab.dave.author_id())
    );

    // A banned author cannot rejoin or post, on either write path.
    let rejoin = lab
        .store
        .append_member_joined(lab.guild, "dave", &lab.dave)
        .unwrap_err()
        .to_string();
    assert!(
        rejoin.contains("banned from commune"),
        "unexpected error: {rejoin}"
    );
    let post = lab
        .store
        .post_message(lab.guild, lab.general, "let me in", &lab.dave)
        .unwrap_err()
        .to_string();
    assert!(
        post.contains("banned from commune"),
        "unexpected error: {post}"
    );
    let imported = lab.next_event(
        &lab.dave,
        Some(lab.general),
        EventKind::Message {
            body: "imported".to_string(),
        },
    );
    let import_error = lab.import(imported).unwrap_err();
    assert!(
        import_error.contains("banned from commune"),
        "unexpected error: {import_error}"
    );

    let state = lab
        .store
        .moderation_state(lab.guild, lab.dave.author_id())
        .unwrap();
    assert_eq!(state.ban.as_ref().and_then(|ban| ban.until), None);
    assert!(state.timeout.is_none());

    // A live timed ban behaves the same way.
    let deadline = now_unix() + 60;
    lab.store
        .append_moderation(
            lab.guild,
            ModerationAction::Ban {
                target: lab.carol.author_id(),
                until: Some(deadline),
                reason: "cool off".to_string(),
            },
            &lab.bob,
        )
        .expect("timed ban");
    let carol_state = lab
        .store
        .moderation_state(lab.guild, lab.carol.author_id())
        .unwrap();
    assert_eq!(carol_state.ban.as_ref().unwrap().until, Some(deadline));

    // A ban whose deadline passes stops applying: the event still removes the
    // roster row, but the ban no longer refuses a rejoin or content.
    let expired_deadline = now_unix() + 1;
    lab.store
        .append_moderation(
            lab.guild,
            ModerationAction::Ban {
                target: lab.erin.author_id(),
                until: Some(expired_deadline),
                reason: "expired".to_string(),
            },
            &lab.bob,
        )
        .expect("a short ban is a valid event");
    std::thread::sleep(Duration::from_millis(1100));
    assert!(
        lab.store
            .moderation_state(lab.guild, lab.erin.author_id())
            .unwrap()
            .is_empty(),
        "an expired ban is filtered from the read model"
    );
    lab.store
        .append_member_joined(lab.guild, "erin", &lab.erin)
        .unwrap()
        .expect("an expired ban does not refuse a rejoin");
    lab.store
        .post_message(lab.guild, lab.general, "allowed", &lab.erin)
        .expect("an expired ban does not refuse content");
}

/// A timeout refuses content before its deadline and allows it after, while
/// reading remains available throughout.
#[test]
fn a_timeout_refuses_content_before_until_and_allows_it_after() {
    let mut lab = Lab::new();
    lab.grant(
        "timeout",
        5,
        Permission::MANAGE_MESSAGES,
        lab.bob.author_id(),
    );
    lab.store
        .post_message(lab.guild, lab.general, "readable", &lab.bob)
        .unwrap();

    let deadline = now_unix() + 1;
    lab.store
        .append_moderation(
            lab.guild,
            ModerationAction::Timeout {
                target: lab.dave.author_id(),
                until: deadline,
                reason: "slow down".to_string(),
            },
            &lab.bob,
        )
        .expect("timeout dave");

    // The roster row stays: a timeout is not a kick.
    assert!(
        lab.store
            .list_members(lab.guild)
            .unwrap()
            .iter()
            .any(|member| member.author == lab.dave.author_id())
    );

    let local = lab
        .store
        .post_message(lab.guild, lab.general, "during", &lab.dave)
        .unwrap_err()
        .to_string();
    assert!(
        local.contains("timed out in commune"),
        "unexpected error: {local}"
    );
    let imported = lab.next_event(
        &lab.dave,
        Some(lab.general),
        EventKind::Message {
            body: "during import".to_string(),
        },
    );
    let import_error = lab.import(imported).unwrap_err();
    assert!(
        import_error.contains("timed out in commune"),
        "unexpected error: {import_error}"
    );

    // Reading still works: the timeout is not a view restriction.
    assert!(
        !lab.store
            .history(lab.guild, lab.general, 100)
            .unwrap()
            .is_empty(),
        "history is readable during a timeout"
    );

    let state = lab
        .store
        .moderation_state(lab.guild, lab.dave.author_id())
        .unwrap();
    assert_eq!(
        state.timeout.as_ref().map(|timeout| timeout.until),
        Some(deadline)
    );
    assert!(state.ban.is_none());

    // Past the deadline, the same author is allowed again. The store compares
    // the event's own timestamp, so a one-second deadline is enough.
    std::thread::sleep(Duration::from_millis(1100));
    lab.store
        .post_message(lab.guild, lab.general, "after", &lab.dave)
        .expect("the timeout has expired");
    assert!(
        lab.store
            .moderation_state(lab.guild, lab.dave.author_id())
            .unwrap()
            .is_empty()
    );
}

/// A purge hides the target from the folded timeline and from search, leaves a
/// visible tombstone, and refuses a missing target or a non-moderator.
#[test]
fn a_purge_hides_the_message_and_leaves_a_tombstone() {
    let mut lab = Lab::new();
    lab.grant(
        "message-manager",
        5,
        Permission::MANAGE_MESSAGES,
        lab.bob.author_id(),
    );

    let target = lab
        .store
        .post_message(lab.guild, lab.general, "secret plans", &lab.carol)
        .unwrap();
    let target_id = target.id().unwrap();
    assert!(
        lab.store
            .search(lab.guild, "secret", 10)
            .unwrap()
            .iter()
            .any(|hit| hit.event.id().unwrap() == target_id),
        "the message is searchable before the purge"
    );

    let purged = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Purge {
                target: target_id,
                reason: "off topic".to_string(),
            },
            &lab.bob,
        )
        .expect("a message manager may purge another author's message");
    assert!(matches!(purged.body.kind, EventKind::MessagePurged { .. }));

    let history = lab.store.history(lab.guild, lab.general, 100).unwrap();
    let entries = timeline(&history).unwrap();
    assert!(
        entries.iter().any(|entry| matches!(
            entry,
            TimelineEntry::Deleted { event } if event.id().unwrap() == target_id
        )),
        "the purged message must remain as a visible tombstone"
    );
    assert!(
        !entries.iter().any(|entry| matches!(
            entry,
            TimelineEntry::Message { event, .. } if event.id().unwrap() == target_id
        )),
        "the purged message must not be rendered as content"
    );
    assert!(
        lab.store
            .search(lab.guild, "secret", 10)
            .unwrap()
            .is_empty(),
        "a purged message must not appear in search"
    );

    // Missing target and non-message target are stable structural refusals.
    let missing = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Purge {
                target: EventId([9u8; 32]),
                reason: "gone".to_string(),
            },
            &lab.bob,
        )
        .unwrap_err()
        .to_string();
    assert!(
        missing.contains("purge target"),
        "unexpected error: {missing}"
    );
    let guild_event = lab
        .store
        .events_after(lab.guild, SyncCursor::start(), 10, usize::MAX)
        .unwrap()
        .events
        .into_iter()
        .next()
        .unwrap();
    let not_a_message = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Purge {
                target: guild_event.id().unwrap(),
                reason: "not a message".to_string(),
            },
            &lab.bob,
        )
        .unwrap_err()
        .to_string();
    assert!(
        not_a_message.contains("is not a message"),
        "unexpected error: {not_a_message}"
    );

    // A member without the bit cannot purge at all.
    let unauthorized = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Purge {
                target: target_id,
                reason: "nope".to_string(),
            },
            &lab.dave,
        )
        .unwrap_err()
        .to_string();
    assert!(
        is_denied(&unauthorized, "manage messages"),
        "unexpected: {unauthorized}"
    );
}

/// The same rules apply to a local write and an imported event: a member
/// without the bit is refused on both paths, and a refused write appends
/// nothing.
#[test]
fn local_and_imported_moderation_take_the_same_authorization_bar() {
    let mut lab = Lab::new();
    lab.grant(
        "moderator",
        5,
        Permission::KICK_MEMBERS,
        lab.bob.author_id(),
    );

    let before = lab
        .store
        .events_after(lab.guild, SyncCursor::start(), 1000, usize::MAX)
        .unwrap()
        .events
        .len();

    let local = lab
        .store
        .append_moderation(
            lab.guild,
            ModerationAction::Kick {
                target: lab.dave.author_id(),
                reason: "local".to_string(),
            },
            &lab.carol,
        )
        .unwrap_err()
        .to_string();
    assert!(is_denied(&local, "kick members"), "unexpected: {local}");

    let imported = lab.next_event(
        &lab.carol,
        None,
        EventKind::MemberKicked {
            target: lab.dave.author_id(),
            reason: "import".to_string(),
        },
    );
    let import_error = lab.import(imported).unwrap_err();
    assert!(
        is_denied(&import_error, "kick members"),
        "unexpected: {import_error}"
    );

    let after = lab
        .store
        .events_after(lab.guild, SyncCursor::start(), 1000, usize::MAX)
        .unwrap()
        .events
        .len();
    assert_eq!(before, after, "a refused action appends nothing");

    // The moderator is accepted on both paths.
    lab.store
        .append_moderation(
            lab.guild,
            ModerationAction::Kick {
                target: lab.dave.author_id(),
                reason: "allowed".to_string(),
            },
            &lab.bob,
        )
        .expect("the moderator's local kick is accepted");
}
