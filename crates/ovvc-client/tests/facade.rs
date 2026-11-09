use ovvc_client::{
    Client, ClientConfig, ClientEvent, EventKind, Identity, Invite, NetworkOptions, StorageConfig,
    Store, shared_storage,
};

#[test]
fn offline_lifecycle_through_the_client_api() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::open_local(dir.path()).unwrap();

    let guild = client.create_guild("frontends").unwrap();
    let channel = client.default_channel(guild.id).unwrap();
    assert_eq!(channel.name, "general");

    let first = client.post_message(guild.id, channel.id, "hello").unwrap();
    assert_eq!(first.body.author, client.author_id());

    client.post_message(guild.id, channel.id, "world").unwrap();

    let history: Vec<_> = client
        .history(guild.id, channel.id, 10)
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.body.kind, EventKind::Message { .. }))
        .collect();
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|event| event.verify().is_ok()));

    // Lookups by name and by id prefix go through the Storage defaults.
    assert_eq!(client.find_guild("frontends").unwrap().id, guild.id);
    assert_eq!(
        client.find_channel(guild.id, "general").unwrap().id,
        channel.id
    );
    assert_eq!(client.list_members(guild.id).unwrap().len(), 1);
}

#[test]
fn custom_storage_backend_is_pluggable() {
    let dir = tempfile::tempdir().unwrap();
    let backend = shared_storage(Store::open(dir.path()).unwrap());

    let client = Client::open(ClientConfig {
        identity: Identity::from_seed([7u8; 32]),
        storage: StorageConfig::Custom(backend.clone()),
    })
    .unwrap();

    let guild = client.create_guild("custom").unwrap();
    let channel = client.default_channel(guild.id).unwrap();
    client
        .post_message(guild.id, channel.id, "via trait object")
        .unwrap();

    // The same backend, viewed through the trait, sees the same events.
    let events = backend
        .lock()
        .unwrap()
        .history(guild.id, channel.id, 10)
        .unwrap();
    assert_eq!(events.len(), 2);
}

#[test]
fn invites_roundtrip_through_the_facade() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::open_local(dir.path()).unwrap();
    let guild = client.create_guild("invites").unwrap();

    let peer = "/ip4/127.0.0.1/tcp/4001/p2p/12D3KooWExampleExampleExampleExampleExample";
    let invite = client
        .create_invite(guild.id, vec![peer.to_string()], Some(3600))
        .unwrap();
    let decoded = Invite::decode(&invite.encode().unwrap()).unwrap();
    decoded.verify().unwrap();
    assert_eq!(decoded.body.guild_id, guild.id);
    assert_eq!(decoded.body.guild_name, "invites");
}

/// Joining a guild this client is already online in cannot emit a fresh
/// `Synced` (the node already exists), so it must succeed immediately instead
/// of waiting out the join timeout and tearing the healthy node down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_an_already_connected_guild_keeps_the_node() {
    use std::time::{Duration, Instant};

    let alice_dir = tempfile::tempdir().unwrap();
    let bob_dir = tempfile::tempdir().unwrap();
    let alice = Client::open_local(alice_dir.path()).unwrap();
    let bob = Client::open_local(bob_dir.path()).unwrap();
    let guild = alice.create_guild("rejoin").unwrap();

    let mut events = alice.subscribe();
    alice
        .connect(
            guild.id,
            NetworkOptions {
                listen: vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap()],
                ..NetworkOptions::default()
            },
        )
        .await
        .unwrap();
    let listen = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(ClientEvent::Listening { guild_id, address }) if guild_id == guild.id => {
                    break address;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("event stream closed")
                }
            }
        }
    })
    .await
    .expect("listener timeout");

    let peer_id = alice.peer_id(guild.id).unwrap();
    let invite = alice
        .create_invite(guild.id, vec![format!("{listen}/p2p/{peer_id}")], None)
        .unwrap();

    let joined = bob
        .join_guild(&invite, NetworkOptions::default())
        .await
        .unwrap();
    assert_eq!(joined.id, guild.id);
    assert!(bob.is_connected(guild.id));

    let started = Instant::now();
    let rejoined = bob
        .join_guild(&invite, NetworkOptions::default())
        .await
        .unwrap();
    assert_eq!(rejoined.id, guild.id);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(bob.is_connected(guild.id));
}

#[test]
fn edits_and_deletes_flow_through_the_facade() {
    use ovvc_client::{TimelineEntry, timeline};

    let dir = tempfile::tempdir().unwrap();
    let client = Client::open_local(dir.path()).unwrap();
    let guild = client.create_guild("editing").unwrap();
    let channel = client.default_channel(guild.id).unwrap();

    let message = client.post_message(guild.id, channel.id, "draft").unwrap();
    let target = message.id().unwrap();
    let edit = client
        .edit_message(guild.id, target, "final version")
        .unwrap();
    assert!(matches!(
        edit.body.kind,
        EventKind::MessageEdited { target: id, .. } if id == target
    ));

    let history = client.history(guild.id, channel.id, 50).unwrap();
    let entries = timeline(&history).unwrap();
    let body = entries
        .iter()
        .find_map(|entry| match entry {
            TimelineEntry::Message { body, edited, .. } => Some((body.as_str(), *edited)),
            _ => None,
        })
        .unwrap();
    assert_eq!(body, ("final version", true));

    let delete = client.delete_message(guild.id, target).unwrap();
    assert!(matches!(
        delete.body.kind,
        EventKind::MessageDeleted { target: id } if id == target
    ));

    let history = client.history(guild.id, channel.id, 50).unwrap();
    let entries = timeline(&history).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, TimelineEntry::Deleted { .. }))
    );
}

/// Local writes are echoed on the client event stream so a frontend does not
/// have to poll storage after every action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_edits_are_echoed_on_the_event_stream() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::open_local(dir.path()).unwrap();
    let guild = client.create_guild("echo").unwrap();
    let channel = client.default_channel(guild.id).unwrap();
    let message = client.post_message(guild.id, channel.id, "draft").unwrap();
    let target = message.id().unwrap();

    let mut events = client.subscribe();
    let edit = client.edit_message(guild.id, target, "final").unwrap();
    let echoed = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .expect("local echo timeout")
        .expect("event stream open");
    match echoed {
        ClientEvent::Event { guild_id, event } => {
            assert_eq!(guild_id, guild.id);
            assert_eq!(event.id().unwrap(), edit.id().unwrap());
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn replies_and_mentions_flow_through_the_facade() {
    use ovvc_client::{TimelineEntry, parse_mentions, timeline};

    let dir = tempfile::tempdir().unwrap();
    let client = Client::open_local(dir.path()).unwrap();
    let guild = client.create_guild("threads").unwrap();
    let channel = client.default_channel(guild.id).unwrap();
    let original = client
        .post_message(guild.id, channel.id, "question")
        .unwrap();
    let target = original.id().unwrap();

    // The parser resolves a name through the roster, and the facade stores the
    // resulting id rather than the text the sender typed.
    let roster = client.list_members(guild.id).unwrap();
    let name = roster
        .iter()
        .find(|member| member.author == client.author_id())
        .expect("the founder is on the roster")
        .display_name
        .clone();
    let mentions = parse_mentions(&format!("answer for @{name}"), &roster);
    assert_eq!(mentions, vec![client.author_id()]);

    let reply = client
        .post_message_full(
            guild.id,
            channel.id,
            &format!("answer for @{name}"),
            Some(target),
            &mentions,
        )
        .unwrap();
    assert_eq!(
        reply.body.kind,
        EventKind::MessageV2 {
            body: format!("answer for @{name}"),
            reply_to: Some(target),
            mentions: vec![client.author_id()],
        }
    );

    let history = client.history(guild.id, channel.id, 50).unwrap();
    let entries = timeline(&history).unwrap();
    let expected = format!("answer for @{name}");
    let (body, reference, mentioned) = entries
        .iter()
        .find_map(|entry| match entry {
            TimelineEntry::Message {
                body,
                reply_to,
                mentions,
                ..
            } if *body == expected => Some((body.as_str(), reply_to.as_ref(), *mentions)),
            _ => None,
        })
        .expect("the reply is in the timeline");
    assert_eq!(body, expected);
    let reference = reference.expect("the reply resolves its target");
    assert_eq!(reference.body.as_deref(), Some("question"));
    assert_eq!(mentioned, [client.author_id()]);
}
