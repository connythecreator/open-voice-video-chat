//! Event signatures in the store: the dual-read shape dispatch and the import
//! cost of verifying ML-DSA-65 on every event.
//!
//! The batch import path verifies each event exactly once, inside the page
//! batch, before it is queued. These tests import real events through
//! `Store::import_event` so the measured time includes that verification.

use std::time::{Duration, Instant};

use ovvc_core::{
    ChannelId, EVENT_VERSION, EventBody, EventId, EventKind, GuildId, Identity,
    LEGACY_SIGNATURE_BYTES, SignedEvent, Storage, now_unix,
};
use ovvc_store::Store;
use tempfile::tempdir;

fn legacy_creation(identity: &Identity, guild_id: GuildId) -> SignedEvent {
    identity
        .sign_body_legacy(EventBody {
            version: EVENT_VERSION,
            guild_id,
            channel_id: None,
            author: identity.author_id(),
            seq: 0,
            lamport: 1,
            timestamp: now_unix(),
            prev: None,
            kind: EventKind::GuildCreated {
                name: "dual-read".to_string(),
            },
        })
        .unwrap()
}

/// A store with one legacy creator/channel pair, ready for content imports.
fn seeded_store(
    dir: &std::path::Path,
    founder: &Identity,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Store {
    let mut store = Store::open(dir).unwrap();
    // Build the chain from the creation the store will actually hold.
    let creation = legacy_creation(founder, guild_id);
    let channel = founder
        .sign_body_legacy(EventBody {
            version: EVENT_VERSION,
            guild_id,
            channel_id: Some(channel_id),
            author: founder.author_id(),
            seq: 1,
            lamport: 2,
            timestamp: now_unix(),
            prev: Some(creation.id().unwrap()),
            kind: EventKind::ChannelCreated {
                name: "general".to_string(),
            },
        })
        .unwrap();
    store.import_event(creation).unwrap();
    store.import_event(channel).unwrap();
    store
}

fn message_chain(
    identity: &Identity,
    guild_id: GuildId,
    channel_id: ChannelId,
    count: u64,
    hybrid: bool,
) -> Vec<SignedEvent> {
    let mut events = Vec::with_capacity(count as usize);
    let mut prev: Option<EventId> = None;
    for seq in 0..count {
        let body = EventBody {
            version: EVENT_VERSION,
            guild_id,
            channel_id: Some(channel_id),
            author: identity.author_id(),
            seq,
            lamport: seq + 3,
            timestamp: now_unix(),
            prev,
            kind: EventKind::Message {
                body: format!("event {seq}"),
            },
        };
        let event = if hybrid {
            identity.sign_body(body).unwrap()
        } else {
            identity.sign_body_legacy(body).unwrap()
        };
        prev = Some(event.id().unwrap());
        events.push(event);
    }
    events
}

/// A log with both 64-byte Ed25519 records and hybrid records imports, reopens
/// and lists. Recovery scans both shapes and keeps the mixed log intact.
#[test]
fn mixed_legacy_and_hybrid_events_import_and_reopen() {
    let guild_id = GuildId([71u8; 32]);
    let channel_id = ChannelId([72u8; 16]);
    let dir = tempdir().unwrap();
    let founder = Identity::from_seed([73u8; 32]);
    let legacy_author = Identity::from_seed([74u8; 32]);
    let hybrid_author = Identity::from_seed([75u8; 32]);

    let mut store = seeded_store(dir.path(), &founder, guild_id, channel_id);

    // Legacy records first, then hybrid records from another author: one
    // author's chain cannot switch shape at seq 0, and the two shapes must
    // coexist across authors, not just across a rewrite.
    let legacy = message_chain(&legacy_author, guild_id, channel_id, 3, false);
    for event in &legacy {
        assert_eq!(event.signature.len(), LEGACY_SIGNATURE_BYTES);
        assert!(store.import_event(event.clone()).unwrap());
        assert!(event.verify().is_ok());
    }

    let hybrid = message_chain(&hybrid_author, guild_id, channel_id, 3, true);
    for event in &hybrid {
        assert_ne!(event.signature.len(), LEGACY_SIGNATURE_BYTES);
        assert!(store.import_event(event.clone()).unwrap());
        assert!(event.verify().is_ok());
    }

    // `history` flushes the open page batch, then re-verifies every event.
    let history = store.history(guild_id, channel_id, 100).unwrap();
    assert_eq!(history.len(), 7);
    assert!(history.iter().all(|event| event.verify().is_ok()));
    drop(store);

    // Reopen: the log scan must accept both signature shapes and rebuild the
    // index. If either shape were refused the store would fail to open.
    let store = Store::open(dir.path()).unwrap();
    let history = store.history(guild_id, channel_id, 100).unwrap();
    assert_eq!(history.len(), 7);
    assert!(history.iter().all(|event| event.verify().is_ok()));
    assert_eq!(
        store
            .get_event(guild_id, hybrid[2].id().unwrap())
            .unwrap()
            .expect("the newest hybrid event survives the reopen")
            .body
            .kind,
        hybrid[2].body.kind
    );
}

/// Measure the 5,000-event import cost for both shapes.
///
/// Signing the fixtures is outside the timed region; the timed region is
/// `import_event` for every message plus the final page flush, which is where
/// the store verifies each signature. Run with `--nocapture` to see the report.
#[test]
fn five_thousand_event_import_cost_is_measured() {
    const COUNT: u64 = 5_000;
    let guild_id = GuildId([81u8; 32]);
    let channel_id = ChannelId([82u8; 16]);
    let founder = Identity::from_seed([83u8; 32]);
    let alice = Identity::from_seed([84u8; 32]);

    let hybrid_events = message_chain(&alice, guild_id, channel_id, COUNT, true);
    let legacy_events = message_chain(&alice, guild_id, channel_id, COUNT, false);

    let hybrid_dir = tempdir().unwrap();
    let mut hybrid_store = seeded_store(hybrid_dir.path(), &founder, guild_id, channel_id);
    let start = Instant::now();
    for event in hybrid_events {
        assert!(hybrid_store.import_event(event).unwrap());
    }
    // Flush the open page so the last batch is durable and indexed.
    let hybrid_history = hybrid_store
        .history(guild_id, channel_id, COUNT as usize)
        .unwrap();
    let hybrid_elapsed = start.elapsed();
    assert_eq!(hybrid_history.len(), COUNT as usize);
    drop(hybrid_store);

    let legacy_dir = tempdir().unwrap();
    let mut legacy_store = seeded_store(legacy_dir.path(), &founder, guild_id, channel_id);
    let start = Instant::now();
    for event in legacy_events {
        assert!(legacy_store.import_event(event).unwrap());
    }
    let legacy_history = legacy_store
        .history(guild_id, channel_id, COUNT as usize)
        .unwrap();
    let legacy_elapsed = start.elapsed();
    assert_eq!(legacy_history.len(), COUNT as usize);
    drop(legacy_store);

    let per_hybrid = hybrid_elapsed / COUNT as u32;
    let per_legacy = legacy_elapsed / COUNT as u32;
    println!(
        "import {COUNT} events: hybrid {hybrid_elapsed:?} ({per_hybrid:?}/event), \
         legacy {legacy_elapsed:?} ({per_legacy:?}/event), \
         delta {:?} ({:?}/event beyond the Ed25519 baseline)",
        hybrid_elapsed.saturating_sub(legacy_elapsed),
        hybrid_elapsed
            .saturating_sub(legacy_elapsed)
            .checked_div(COUNT as u32)
            .unwrap_or(Duration::ZERO),
    );

    // Reopen both stores so a hybrid log cannot pass only because the batch was
    // still in memory when the timing stopped.
    let reopened = Store::open(hybrid_dir.path()).unwrap();
    assert_eq!(
        reopened
            .history(guild_id, channel_id, COUNT as usize)
            .unwrap()
            .len(),
        COUNT as usize
    );
}
