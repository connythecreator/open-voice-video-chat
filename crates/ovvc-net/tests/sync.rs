use std::time::Duration;

use ovvc_core::{EventKind, Identity, shared_storage};
use ovvc_net::node::{NodeConfig, NodeEvent, start};
use ovvc_store::Store;
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_nodes_sync_signed_messages() {
    let alice = Identity::from_seed([11u8; 32]);
    let bob = Identity::from_seed([12u8; 32]);
    let alice_dir = tempdir().unwrap();
    let bob_dir = tempdir().unwrap();

    let alice_store = shared_storage(Store::open(alice_dir.path()).unwrap());
    let bob_store = shared_storage(Store::open(bob_dir.path()).unwrap());

    let created = alice_store
        .lock()
        .unwrap()
        .create_guild("networked", &alice)
        .unwrap();
    let guild_id = created.guild.id;
    let channel_id = created.general.id;
    alice_store
        .lock()
        .unwrap()
        .post_message(guild_id, channel_id, "hello from alice", &alice)
        .unwrap();

    let (alice_tx, mut alice_rx) = mpsc::unbounded_channel();
    let alice_node = start(
        NodeConfig {
            identity_seed: alice.seed(),
            guild_id,
            store: alice_store.clone(),
            listen: vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap()],
            dial: Vec::new(),
            relay: None,
            enable_upnp: false,
            enable_natpmp: false,
        },
        alice_tx,
    )
    .await
    .unwrap();

    let listen_addr = timeout(Duration::from_secs(5), async {
        loop {
            match alice_rx.recv().await {
                Some(NodeEvent::Listening(address)) => return address,
                Some(NodeEvent::Error(error)) => panic!("alice network error: {error}"),
                Some(_) => {}
                None => panic!("alice node stopped"),
            }
        }
    })
    .await
    .expect("alice listener timeout");
    let dial_addr = listen_addr.with_p2p(alice_node.peer_id).unwrap();

    let (bob_tx, mut bob_rx) = mpsc::unbounded_channel();
    let bob_node = start(
        NodeConfig {
            identity_seed: bob.seed(),
            guild_id,
            store: bob_store.clone(),
            listen: Vec::new(),
            dial: vec![dial_addr],
            relay: None,
            enable_upnp: false,
            enable_natpmp: false,
        },
        bob_tx,
    )
    .await
    .unwrap();

    timeout(Duration::from_secs(10), async {
        loop {
            if bob_store
                .lock()
                .unwrap()
                .get_guild(guild_id)
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("bob did not sync guild");

    let bob_messages: Vec<_> = bob_store
        .lock()
        .unwrap()
        .history(guild_id, channel_id, 50)
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.body.kind, EventKind::Message { .. }))
        .collect();
    assert_eq!(bob_messages.len(), 1);
    assert_eq!(
        bob_messages[0].body.kind,
        EventKind::Message {
            body: "hello from alice".to_string()
        }
    );
    assert!(bob_messages[0].verify().is_ok());

    let bob_event = bob_store
        .lock()
        .unwrap()
        .post_message(guild_id, channel_id, "hello from bob", &bob)
        .unwrap();
    bob_node.broadcast(bob_event);

    timeout(Duration::from_secs(10), async {
        loop {
            let messages: Vec<_> = alice_store
                .lock()
                .unwrap()
                .history(guild_id, channel_id, 50)
                .unwrap()
                .into_iter()
                .filter(|event| matches!(event.body.kind, EventKind::Message { .. }))
                .collect();
            if messages.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("alice did not receive bob's message");

    let alice_messages: Vec<_> = alice_store
        .lock()
        .unwrap()
        .history(guild_id, channel_id, 50)
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.body.kind, EventKind::Message { .. }))
        .collect();
    assert_eq!(alice_messages.len(), 2);
    assert_eq!(alice_messages[1].body.author, bob.author_id());
    assert!(alice_messages[1].verify().is_ok());

    // Drain a little so background tasks can process connection events.
    let _ = timeout(Duration::from_millis(100), bob_rx.recv()).await;

    alice_node.shutdown();
    bob_node.shutdown();
}
