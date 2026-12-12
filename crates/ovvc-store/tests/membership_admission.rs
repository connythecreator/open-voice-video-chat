//! Negative coverage for Stage 2 roster admission at the import boundary.
//!
//! These tests exercise a real on-disk `Store`, a real Ed25519 identity and a
//! real signed invite. They assert on the stable error prefixes the CLI and the
//! network layer surface, not on internal flags.

use ovvc_core::{
    AdmissionProof, EVENT_VERSION, EventBody, EventKind, GuildId, Identity, Invite, SignedEvent,
    Storage, now_unix,
};
use ovvc_store::Store;
use tempfile::tempdir;

fn alice_guild(store: &mut Store) -> (Identity, GuildId, ovvc_core::ChannelId) {
    let alice = Identity::from_seed([41u8; 32]);
    let created = store.create_guild("membership-lab", &alice).unwrap();
    (alice, created.guild.id, created.general.id)
}

fn signed(
    identity: &Identity,
    guild_id: GuildId,
    channel_id: Option<ovvc_core::ChannelId>,
    seq: u64,
    lamport: u64,
    prev: Option<ovvc_core::EventId>,
    kind: EventKind,
) -> SignedEvent {
    identity
        .sign_body(EventBody {
            version: EVENT_VERSION,
            guild_id,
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

fn join_event(
    identity: &Identity,
    guild_id: GuildId,
    invitation: &Invite,
    lamport: u64,
) -> SignedEvent {
    signed(
        identity,
        guild_id,
        None,
        0,
        lamport,
        None,
        EventKind::MemberJoinedV2 {
            display_name: identity.author_id().short(),
            admission: AdmissionProof::new(invitation.clone()),
        },
    )
}

fn invite(
    founder: &Identity,
    guild_id: GuildId,
    single_use: bool,
    invitee: Option<ovvc_core::AuthorId>,
) -> Invite {
    Invite::new_with_admission(
        guild_id,
        "membership-lab".to_string(),
        founder,
        founder.author_id(),
        Vec::new(),
        Some(now_unix() + 3_600),
        single_use,
        invitee,
    )
    .unwrap()
}

#[test]
fn validate_import_refuses_content_from_a_non_member() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, channel_id) = alice_guild(&mut store);
    store.adopt_roster(guild_id, &alice).unwrap();
    assert!(store.roster_established(guild_id).unwrap());

    let stranger = Identity::from_seed([42u8; 32]);
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let forged = signed(
        &stranger,
        guild_id,
        Some(channel_id),
        0,
        lamport,
        None,
        EventKind::Message {
            body: "not a member".to_string(),
        },
    );
    let error = store.import_event(forged).unwrap_err().to_string();
    assert!(
        error.contains("author not on the roster"),
        "unexpected error: {error}"
    );
    assert!(error.contains(&stranger.author_id().to_string()), "{error}");
    assert!(error.contains(&guild_id.to_string()), "{error}");
}

#[test]
fn validate_import_refuses_legacy_join_after_adoption() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, _channel_id) = alice_guild(&mut store);
    store.adopt_roster(guild_id, &alice).unwrap();

    let stranger = Identity::from_seed([43u8; 32]);
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let legacy_join = signed(
        &stranger,
        guild_id,
        None,
        0,
        lamport,
        None,
        EventKind::MemberJoined {
            display_name: "mallory".to_string(),
        },
    );
    let error = store.import_event(legacy_join).unwrap_err().to_string();
    assert!(
        error.contains("admission proof required"),
        "unexpected error: {error}"
    );
}

#[test]
fn validate_import_allows_membership_kinds_with_admission_proof() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, _channel_id) = alice_guild(&mut store);
    store.adopt_roster(guild_id, &alice).unwrap();

    let bob = Identity::from_seed([44u8; 32]);
    let invitation = invite(&alice, guild_id, false, Some(bob.author_id()));
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let joined = join_event(&bob, guild_id, &invitation, lamport);
    assert!(store.import_event(joined.clone()).unwrap());
    assert!(
        store
            .list_members(guild_id)
            .unwrap()
            .iter()
            .any(|member| member.author == bob.author_id())
    );

    // The exact event replayed is idempotent, not a roster conflict.
    assert!(!store.import_event(joined).unwrap());

    // A rename from that now-admitted member is allowed through the same
    // membership path. Fetch its predecessor so the chain shape is valid.
    let prev = store
        .events_after(
            guild_id,
            ovvc_core::SyncCursor::start(),
            500,
            8 * 1024 * 1024,
        )
        .unwrap()
        .events
        .into_iter()
        .find(|event| event.body.author == bob.author_id())
        .and_then(|event| event.id().ok());
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let renamed = signed(
        &bob,
        guild_id,
        None,
        1,
        lamport,
        prev,
        EventKind::MemberRenamed {
            display_name: "bob".to_string(),
        },
    );
    assert!(store.import_event(renamed).unwrap());
}

#[test]
fn single_use_invite_is_refused_on_second_author() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, _channel_id) = alice_guild(&mut store);
    store.adopt_roster(guild_id, &alice).unwrap();

    let bob = Identity::from_seed([45u8; 32]);
    let carol = Identity::from_seed([46u8; 32]);
    let invitation = invite(&alice, guild_id, true, None);

    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    assert!(
        store
            .import_event(join_event(&bob, guild_id, &invitation, lamport))
            .unwrap()
    );

    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let error = store
        .import_event(join_event(&carol, guild_id, &invitation, lamport))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("invite already used"),
        "unexpected error: {error}"
    );
    assert!(
        !store
            .list_members(guild_id)
            .unwrap()
            .iter()
            .any(|member| member.author == carol.author_id())
    );
}

#[test]
fn multi_use_invite_admits_two_authors() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, _channel_id) = alice_guild(&mut store);
    store.adopt_roster(guild_id, &alice).unwrap();

    let bob = Identity::from_seed([47u8; 32]);
    let carol = Identity::from_seed([48u8; 32]);
    let invitation = invite(&alice, guild_id, false, None);

    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    assert!(
        store
            .import_event(join_event(&bob, guild_id, &invitation, lamport))
            .unwrap()
    );
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    assert!(
        store
            .import_event(join_event(&carol, guild_id, &invitation, lamport))
            .unwrap()
    );

    let members = store.list_members(guild_id).unwrap();
    assert!(
        members
            .iter()
            .any(|member| member.author == bob.author_id())
    );
    assert!(
        members
            .iter()
            .any(|member| member.author == carol.author_id())
    );
}

#[test]
fn legacy_guild_accepts_until_roster_is_adopted() {
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let (alice, guild_id, channel_id) = alice_guild(&mut store);
    assert!(!store.roster_established(guild_id).unwrap());

    let stranger = Identity::from_seed([49u8; 32]);
    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let legacy_message = signed(
        &stranger,
        guild_id,
        Some(channel_id),
        0,
        lamport,
        None,
        EventKind::Message {
            body: "legacy peer".to_string(),
        },
    );
    assert!(store.import_event(legacy_message.clone()).unwrap());
    let first_id = legacy_message.id().unwrap();

    store.adopt_roster(guild_id, &alice).unwrap();
    assert!(store.roster_established(guild_id).unwrap());

    let lamport = store.guild_lamport(guild_id).unwrap() + 1;
    let blocked = signed(
        &stranger,
        guild_id,
        Some(channel_id),
        1,
        lamport,
        Some(first_id),
        EventKind::Message {
            body: "after adoption".to_string(),
        },
    );
    let error = store.import_event(blocked).unwrap_err().to_string();
    assert!(
        error.contains("author not on the roster"),
        "unexpected error: {error}"
    );
}

#[test]
fn roster_marker_survives_reopen() {
    let dir = tempdir().unwrap();
    let guild_id;
    {
        let mut store = Store::open(dir.path()).unwrap();
        let (alice, created, _channel_id) = alice_guild(&mut store);
        guild_id = created;
        store.adopt_roster(guild_id, &alice).unwrap();
        assert!(store.roster_established(guild_id).unwrap());
    }
    let store = Store::open(dir.path()).unwrap();
    assert!(store.roster_established(guild_id).unwrap());
}
