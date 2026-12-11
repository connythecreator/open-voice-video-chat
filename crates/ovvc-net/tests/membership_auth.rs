//! Stage 2 network admission: a peer that cannot prove guild membership is
//! refused on every request path, a joiner is admitted by its Hello proof, and
//! a legacy guild keeps working until it adopts a roster.
//!
//! These are real libp2p nodes on loopback with real stores, real identities
//! and real signatures. Set `OVVC_NET_ALLOW_LOCAL=1` when running them (the
//! helper below does it for `cargo test` as well).

use std::sync::Once;
use std::time::Duration;

use futures::StreamExt;
use libp2p::identity;
use libp2p::request_response::{self, ProtocolSupport, cbor};
use libp2p::swarm::NetworkBehaviour;
use libp2p::{Multiaddr, StreamProtocol, SwarmBuilder, noise, tcp, yamux};
use ovvc_control::{ControlFrame, ControlKind, SessionId};
use ovvc_core::{
    AdmissionProof, AttachmentId, AuthorId, CallId, ChannelId, EVENT_VERSION, EventBody, EventKind,
    GuildId, Identity, Invite, SignedEvent, Storage, SyncCursor, now_unix, shared_storage,
};
use ovvc_media::{MediaKind, MediaPacket};
use ovvc_net::node::{NodeConfig, NodeEvent, start, start_with_expected_founder_and_admission};
use ovvc_store::Store;
use serde::{Deserialize, Serialize};
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio::time::timeout;

const LOOPBACK: &str = "/ip4/127.0.0.1/tcp/0";
const WAIT: Duration = Duration::from_secs(15);

fn allow_loopback() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // The test binary owns this variable; every test calls this before it
        // starts a node. Edition 2024 makes the mutation explicit.
        unsafe { std::env::set_var("OVVC_NET_ALLOW_LOCAL", "1") };
    });
}

fn config(identity: &Identity, guild_id: GuildId, store: ovvc_core::SharedStorage) -> NodeConfig {
    NodeConfig {
        identity_seed: identity.seed(),
        guild_id,
        store,
        listen: vec![LOOPBACK.parse().unwrap()],
        dial: Vec::new(),
        relay: None,
        enable_upnp: false,
        enable_natpmp: false,
        stun_servers: Vec::new(),
        low_bandwidth: None,
        courier: Default::default(),
    }
}

async fn listening(rx: &mut mpsc::UnboundedReceiver<NodeEvent>) -> Multiaddr {
    timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Some(NodeEvent::Listening(address)) => return address,
                Some(NodeEvent::Error(error)) => panic!("node error during startup: {error}"),
                Some(_) => {}
                None => panic!("node stopped before listening"),
            }
        }
    })
    .await
    .expect("listener timeout")
}

async fn wait_error(rx: &mut mpsc::UnboundedReceiver<NodeEvent>, needle: &str) -> String {
    timeout(WAIT, async {
        loop {
            match rx.recv().await {
                Some(NodeEvent::Error(message)) if message.contains(needle) => return message,
                Some(_) => {}
                None => panic!("node stopped while waiting for {needle:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for error containing {needle:?}"))
}

fn signed(
    identity: &Identity,
    guild_id: GuildId,
    channel_id: Option<ChannelId>,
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

fn invite_for(
    founder: &Identity,
    guild_id: GuildId,
    invitee: Option<AuthorId>,
    expires_at: Option<u64>,
) -> Invite {
    Invite::new_with_admission(
        guild_id,
        "network membership".to_string(),
        founder,
        founder.author_id(),
        Vec::new(),
        expires_at,
        false,
        invitee,
    )
    .unwrap()
}

/// An identity whose libp2p peer id sorts after `alice`.
///
/// The node tie-break on a mutual dial gives the Hello to the larger peer id:
/// the larger side closes its inbound connection and sends over the outbound
/// one. A joiner whose peer id is larger is therefore the side that reliably
/// presents its admission proof, instead of depending on mDNS timing.
fn larger_than(alice: &Identity, start: u8) -> Identity {
    let alice_peer = ovvc_net::peer_id_for_author(alice.author_id()).unwrap();
    for offset in 0..=255u16 {
        let seed = start.wrapping_add(offset as u8);
        let candidate = Identity::from_seed([seed; 32]);
        if candidate.author_id() == alice.author_id() {
            continue;
        }
        let peer = ovvc_net::peer_id_for_author(candidate.author_id()).unwrap();
        if peer > alice_peer {
            return candidate;
        }
    }
    panic!("no seed larger than alice in one byte");
}

/// Alice's guild with a roster marker, one message, and no other member.
///
/// The temporary directory is leaked deliberately: the store keeps open file
/// handles for the test's lifetime and the process exits after it.
fn alice_guild() -> (Identity, GuildId, ChannelId, ovvc_core::SharedStorage) {
    let alice = Identity::from_seed([71u8; 32]);
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let created = store.create_guild("network membership", &alice).unwrap();
    store
        .post_message(
            created.guild.id,
            created.general.id,
            "hello from the founder",
            &alice,
        )
        .unwrap();
    store.adopt_roster(created.guild.id, &alice).unwrap();
    std::mem::forget(dir);
    (
        alice,
        created.guild.id,
        created.general.id,
        shared_storage(store),
    )
}

fn import_all(from: &ovvc_core::SharedStorage, to: &ovvc_core::SharedStorage, guild_id: GuildId) {
    let events = {
        let store = from.lock().unwrap();
        store
            .events_after(guild_id, SyncCursor::start(), 500, 8 * 1024 * 1024)
            .unwrap()
            .events
    };
    let mut store = to.lock().unwrap();
    for event in events {
        store.import_event(event).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stranger_is_refused_on_sync_and_deliver() {
    allow_loopback();
    let (alice, guild_id, _channel_id, alice_store) = alice_guild();

    let (mut alice_rx, alice_node) = {
        let (tx, rx) = mpsc::unbounded_channel();
        let node = start(config(&alice, guild_id, alice_store.clone()), tx)
            .await
            .unwrap();
        (rx, node)
    };
    let listen = listening(&mut alice_rx).await;
    let dial = listen.with_p2p(alice_node.peer_id).unwrap();

    let stranger = larger_than(&alice, 0x90);
    let stranger_dir = tempdir().unwrap();
    let stranger_store = shared_storage(Store::open(stranger_dir.path()).unwrap());
    let (stranger_tx, mut stranger_rx) = mpsc::unbounded_channel();
    let mut stranger_config = config(&stranger, guild_id, stranger_store);
    stranger_config.listen = Vec::new();
    stranger_config.dial = vec![dial];
    let stranger_node = start(stranger_config, stranger_tx).await.unwrap();

    // The automatic Sync after Hello is the first refusal.
    let sync_error = wait_error(&mut stranger_rx, "membership required").await;
    assert!(
        sync_error.contains(&stranger.author_id().to_string()),
        "{sync_error}"
    );
    assert!(sync_error.contains(&guild_id.to_string()), "{sync_error}");

    // Deliver of a signed Message is refused at the handler, not only by the
    // store, and the forged event never lands.
    let forged = signed(
        &stranger,
        guild_id,
        Some(ChannelId([7u8; 16])),
        0,
        1,
        None,
        EventKind::Message {
            body: "not admitted".to_string(),
        },
    );
    let forged_id = forged.id().unwrap();
    stranger_node.broadcast(forged);
    let deliver_error = wait_error(&mut stranger_rx, "membership required").await;
    assert!(deliver_error.contains(&stranger.author_id().to_string()));
    assert!(!alice_store.lock().unwrap().has_event(forged_id).unwrap());

    // Control, Blob and Media take the same gate.
    let frame = ControlFrame::sign(
        &stranger,
        guild_id,
        SessionId([1u8; 16]),
        0,
        ControlKind::Ping { nonce: 1 },
        1,
    )
    .unwrap();
    stranger_node.send_control(frame);
    let control_error = wait_error(&mut stranger_rx, "membership required").await;
    assert!(control_error.contains(&stranger.author_id().to_string()));

    let receiver = stranger_node
        .fetch_blob(AttachmentId([9u8; 32]))
        .expect("blob request accepted");
    let blob_error = timeout(WAIT, receiver)
        .await
        .expect("blob response timeout")
        .expect("blob reply channel")
        .expect_err("non-member blob fetch must fail");
    assert!(
        blob_error.contains("membership required"),
        "unexpected blob error: {blob_error}"
    );

    let packet = MediaPacket::new(
        MediaKind::Audio,
        CallId([3u8; 16]),
        stranger.author_id(),
        0,
        now_unix(),
        Vec::new(),
    )
    .unwrap();
    stranger_node.send_media(ChannelId([7u8; 16]), packet, vec![alice_node.peer_id]);
    let media_error = wait_error(&mut stranger_rx, "membership required").await;
    assert!(media_error.contains(&stranger.author_id().to_string()));
    std::mem::forget(stranger_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn member_joins_with_a_proof_and_syncs_and_delivers() {
    allow_loopback();
    let (alice, guild_id, channel_id, alice_store) = alice_guild();

    let bob = larger_than(&alice, 0xB0);
    let bob_dir = tempdir().unwrap();
    let bob_store = shared_storage(Store::open(bob_dir.path()).unwrap());
    import_all(&alice_store, &bob_store, guild_id);

    let proof = invite_for(&alice, guild_id, Some(bob.author_id()), None);
    let join_event = {
        let mut store = bob_store.lock().unwrap();
        store
            .append_member_joined_v2(
                guild_id,
                &bob.author_id().short(),
                AdmissionProof::new(proof),
                &bob,
            )
            .unwrap()
            .expect("new member event")
    };
    alice_store
        .lock()
        .unwrap()
        .import_event(join_event.clone())
        .expect("founder imports bob's proof-backed join");
    assert!(
        alice_store
            .lock()
            .unwrap()
            .list_members(guild_id)
            .unwrap()
            .iter()
            .any(|member| member.author == bob.author_id()),
        "founder roster did not record bob"
    );
    assert!(
        bob_store
            .lock()
            .unwrap()
            .list_members(guild_id)
            .unwrap()
            .iter()
            .any(|member| member.author == bob.author_id()),
        "bob roster did not record bob"
    );

    let (mut alice_rx, alice_node) = {
        let (tx, rx) = mpsc::unbounded_channel();
        let node = start(config(&alice, guild_id, alice_store.clone()), tx)
            .await
            .unwrap();
        (rx, node)
    };
    let listen = listening(&mut alice_rx).await;
    let dial = listen.with_p2p(alice_node.peer_id).unwrap();

    let (bob_tx, mut bob_rx) = mpsc::unbounded_channel();
    let mut bob_config = config(&bob, guild_id, bob_store.clone());
    bob_config.listen = Vec::new();
    bob_config.dial = vec![dial];
    let bob_node = start(bob_config, bob_tx).await.unwrap();

    // The founder's history reaches the member (Sync is admitted from the
    // roster, with no proof presented on this connection).
    timeout(WAIT, async {
        loop {
            match bob_rx.recv().await {
                Some(NodeEvent::Synced(peer)) => {
                    assert_eq!(
                        peer, alice_node.peer_id,
                        "bob synced with an unexpected peer"
                    );
                    break;
                }
                Some(_) => {}
                None => panic!("bob node stopped"),
            }
        }
    })
    .await
    .expect("bob did not sync");

    // The member's own event is accepted by the founder.
    let lamport = alice_store.lock().unwrap().guild_lamport(guild_id).unwrap() + 1;
    let message = signed(
        &bob,
        guild_id,
        Some(channel_id),
        1,
        lamport,
        Some(join_event.id().unwrap()),
        EventKind::Message {
            body: "member here".to_string(),
        },
    );
    let message_id = message.id().unwrap();
    bob_node.broadcast(message);

    timeout(WAIT, async {
        loop {
            if alice_store.lock().unwrap().has_event(message_id).unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("founder did not import the member's message");
    std::mem::forget(bob_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hello_admission_proof_mismatches_are_refused() {
    allow_loopback();
    let (alice, guild_id, _channel_id, alice_store) = alice_guild();

    let (mut alice_rx, alice_node) = {
        let (tx, rx) = mpsc::unbounded_channel();
        let node = start(config(&alice, guild_id, alice_store.clone()), tx)
            .await
            .unwrap();
        (rx, node)
    };
    let listen = listening(&mut alice_rx).await;
    let dial = listen.with_p2p(alice_node.peer_id).unwrap();

    let mallory = Identity::from_seed([75u8; 32]);
    let other_guild = GuildId([0xAB; 32]);

    for (index, expected) in [
        "minted for another author",
        "names another commune",
        "invite has expired",
        "names founder",
    ]
    .into_iter()
    .enumerate()
    {
        let joiner = larger_than(&alice, 0x40 + (index as u8) * 0x20);
        let proof = match index {
            0 => invite_for(&alice, guild_id, Some(alice.author_id()), None),
            1 => invite_for(&alice, other_guild, Some(joiner.author_id()), None),
            2 => invite_for(
                &alice,
                guild_id,
                Some(joiner.author_id()),
                Some(now_unix().saturating_sub(1)),
            ),
            _ => invite_for(&mallory, guild_id, Some(joiner.author_id()), None),
        };
        let dir = tempdir().unwrap();
        let store = shared_storage(Store::open(dir.path()).unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut joiner_config = config(&joiner, guild_id, store);
        joiner_config.listen = Vec::new();
        joiner_config.dial = vec![dial.clone()];
        let joiner_node = start_with_expected_founder_and_admission(
            joiner_config,
            Some(alice.author_id()),
            Some(AdmissionProof::new(proof)),
            tx,
        )
        .await
        .unwrap();
        let message = wait_error(&mut rx, "admission proof rejected").await;
        assert!(
            message.contains(expected),
            "case {index}: expected {expected:?} in {message}"
        );
        drop(joiner_node);
        std::mem::forget(dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_guild_admits_until_the_roster_is_adopted() {
    allow_loopback();
    let alice = Identity::from_seed([76u8; 32]);
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let created = store.create_guild("legacy lab", &alice).unwrap();
    let guild_id = created.guild.id;
    let channel_id = created.general.id;
    assert!(!store.roster_established(guild_id).unwrap());
    let alice_store = shared_storage(store);

    let (mut alice_rx, alice_node) = {
        let (tx, rx) = mpsc::unbounded_channel();
        let node = start(config(&alice, guild_id, alice_store.clone()), tx)
            .await
            .unwrap();
        (rx, node)
    };
    let listen = listening(&mut alice_rx).await;
    let dial = listen.with_p2p(alice_node.peer_id).unwrap();

    let peer = larger_than(&alice, 0xD0);
    let peer_dir = tempdir().unwrap();
    let peer_store = shared_storage(Store::open(peer_dir.path()).unwrap());
    import_all(&alice_store, &peer_store, guild_id);
    let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
    let mut peer_config = config(&peer, guild_id, peer_store.clone());
    peer_config.listen = Vec::new();
    peer_config.dial = vec![dial];
    let peer_node = start(peer_config, peer_tx).await.unwrap();

    // No roster marker: the peer's sync is served, so the old model still
    // works after the upgrade.
    timeout(WAIT, async {
        loop {
            match peer_rx.recv().await {
                Some(NodeEvent::Synced(remote)) if remote == alice_node.peer_id => break,
                Some(_) => {}
                None => panic!("peer node stopped"),
            }
        }
    })
    .await
    .expect("legacy guild did not serve a sync");

    // The founder adopts, and the same peer's next delivery is refused.
    {
        let mut store = alice_store.lock().unwrap();
        store.adopt_roster(guild_id, &alice).unwrap();
        assert!(store.roster_established(guild_id).unwrap());
    }
    let lamport = alice_store.lock().unwrap().guild_lamport(guild_id).unwrap() + 1;
    let blocked = signed(
        &peer,
        guild_id,
        Some(channel_id),
        0,
        lamport,
        None,
        EventKind::Message {
            body: "after adoption".to_string(),
        },
    );
    peer_node.broadcast(blocked);
    let refusal = wait_error(&mut peer_rx, "membership required").await;
    assert!(refusal.contains(&peer.author_id().to_string()));
    std::mem::forget(peer_dir);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldRequest;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldResponse;

#[derive(NetworkBehaviour)]
struct OldPeerBehaviour {
    rr: cbor::Behaviour<OldRequest, OldResponse>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_protocol_peer_is_refused_with_the_version_message() {
    allow_loopback();
    // A peer that only speaks the previous protocol major. It does not need a
    // store or an identity shared with ovvc; it only has to negotiate.
    let key = identity::Keypair::generate_ed25519();
    let old_peer = key.public().to_peer_id();
    let mut old_swarm = SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )
        .unwrap()
        .with_behaviour(|_| OldPeerBehaviour {
            rr: cbor::Behaviour::new(
                [(StreamProtocol::new("/ovvc/4"), ProtocolSupport::Full)],
                request_response::Config::default(),
            ),
        })
        .unwrap()
        .build();
    old_swarm.listen_on(LOOPBACK.parse().unwrap()).unwrap();
    let old_addr = timeout(WAIT, async {
        loop {
            if let Some(libp2p::swarm::SwarmEvent::NewListenAddr { address, .. }) =
                old_swarm.next().await
            {
                return address;
            }
        }
    })
    .await
    .expect("old peer listener timeout");
    let old_addr = old_addr.with_p2p(old_peer).unwrap();
    tokio::spawn(async move { while old_swarm.next().await.is_some() {} });

    let alice = Identity::from_seed([78u8; 32]);
    let dir = tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let created = store.create_guild("protocol lab", &alice).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut node_config = config(&alice, created.guild.id, shared_storage(store));
    node_config.dial = vec![old_addr];
    let node = start(node_config, tx).await.unwrap();
    let message = wait_error(&mut rx, "/ovvc/5").await;
    assert!(message.contains("/ovvc/4"), "{message}");
    drop(node);
    std::mem::forget(dir);
}
