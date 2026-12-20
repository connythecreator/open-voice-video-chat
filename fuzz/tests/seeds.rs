//! Generate a small valid corpus so the fuzzers start inside the decoders
//! instead of spending their budget rejecting empty input.
//!
//! Run with:
//!   cargo test --manifest-path fuzz/Cargo.toml --test seeds
//!
//! The checked-in corpus under `fuzz/corpus/` was produced by this test. The
//! invite and event seeds carry a placeholder 64-byte signature: both decoders
//! validate the shape and the canonical encoding, while `verify` is the call
//! that checks the signature, so the seeds reach the interesting decode paths
//! without needing a key that is valid under the legacy signing domains.

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ovvc_core::model::{ChannelId, EVENT_VERSION, GuildId, SignedEvent};
use ovvc_core::{Identity, Invite};
use ovvc_ipc::codec::encode_frame;
use ovvc_ipc::types::Frame;
use ovvc_media::courier::{BundleId, CourierBundle, CourierPayload, PayloadId};
use ovvc_net::announce::Announcement;

fn seed_path(root: &Path, target: &str, name: &str) -> PathBuf {
    let dir = root.join("corpus").join(target);
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn write_seed(root: &Path, target: &str, name: &str, bytes: &[u8]) {
    fs::write(seed_path(root, target, name), bytes).unwrap();
}

/// Append an unsigned LEB128 value the way postcard encodes `u32`/`u64`.
fn varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn string(value: &str, out: &mut Vec<u8>) {
    varint(value.len() as u64, out);
    out.extend_from_slice(value.as_bytes());
}

fn strings(values: &[String], out: &mut Vec<u8>) {
    varint(values.len() as u64, out);
    for value in values {
        string(value, out);
    }
}

fn option_u64(value: Option<u64>, out: &mut Vec<u8>) {
    match value {
        None => out.push(0),
        Some(value) => {
            out.push(1);
            varint(value, out);
        }
    }
}

fn placeholder_signature(out: &mut Vec<u8>) {
    varint(64, out);
    out.extend_from_slice(&[0x5a; 64]);
}

/// Encode a version-2 `SignedEvent` around a `(tag, payload)` kind pair.
fn tagged_event(tag: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(EVENT_VERSION);
    out.extend_from_slice(&[1u8; 32]); // guild_id
    out.push(1); // channel_id: Some
    out.extend_from_slice(&[2u8; 16]);
    out.extend_from_slice(&[7u8; 32]); // author
    varint(1, &mut out); // seq
    varint(1, &mut out); // lamport
    varint(1_700_000_000, &mut out); // timestamp
    out.push(0); // prev: None
    varint(u64::from(tag), &mut out);
    varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    placeholder_signature(&mut out);
    out
}

/// The release-aligned invite body: an `INVITE_VERSION` string.
fn release_invite(guild: GuildId, host: [u8; 32], founder: [u8; 32]) -> Vec<u8> {
    let mut out = Vec::new();
    string(ovvc_core::invite::INVITE_VERSION, &mut out);
    out.extend_from_slice(&guild.0);
    string("fuzz guild", &mut out);
    out.extend_from_slice(&host);
    strings(&["/ip4/127.0.0.1/tcp/4001".to_string()], &mut out);
    varint(1_700_000_000, &mut out);
    option_u64(None, &mut out);
    out.extend_from_slice(&founder);
    out.extend_from_slice(&[3u8; 16]); // invite_id
    out.push(0); // single_use
    out.push(0); // invitee: None
    placeholder_signature(&mut out);
    out
}

/// A legacy invite body. `version` picks the shipped shape: 1 has no founder,
/// 2 adds founder, 3 adds the admission fields.
fn legacy_invite(version: u8, guild: GuildId, host: [u8; 32], founder: [u8; 32]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(version);
    out.extend_from_slice(&guild.0);
    string("fuzz guild", &mut out);
    out.extend_from_slice(&host);
    strings(&["/ip4/127.0.0.1/tcp/4001".to_string()], &mut out);
    varint(1_700_000_000, &mut out);
    option_u64(None, &mut out);
    if version >= 2 {
        out.extend_from_slice(&founder);
    }
    if version >= 3 {
        out.extend_from_slice(&[3u8; 16]); // invite_id
        out.push(0); // single_use
        out.push(0); // invitee: None
    }
    placeholder_signature(&mut out);
    out
}

#[test]
fn generate_corpus_seeds() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let identity = Identity::from_seed([7u8; 32]);
    let guild_id = GuildId([1u8; 32]);
    let channel_id = ChannelId([2u8; 16]);
    let host = [7u8; 32];
    let founder = [8u8; 32];

    // --- invite: release-aligned and each legacy shape --------------------
    for (name, bytes) in [
        ("valid_release", release_invite(guild_id, host, founder)),
        ("legacy_v1", legacy_invite(1, guild_id, host, founder)),
        ("legacy_v2", legacy_invite(2, guild_id, host, founder)),
        ("legacy_v3", legacy_invite(3, guild_id, host, founder)),
    ] {
        let text = URL_SAFE_NO_PAD.encode(&bytes);
        assert!(
            Invite::decode(&text).is_ok(),
            "the {name} invite seed must decode"
        );
        write_seed(root, "invite", name, text.as_bytes());
    }

    // --- event: a known kind and an unknown tag ---------------------------
    let message = tagged_event(3, b"\x09fuzz seed");
    assert!(
        SignedEvent::from_bytes(&message).is_ok(),
        "the message event seed must decode"
    );
    write_seed(root, "event", "valid_message", &message);

    // Tag 20 is the reserved roster marker, which this binary stores as
    // `Unknown` today; the payload is preserved verbatim.
    let unknown = tagged_event(20, b"roster");
    assert!(
        SignedEvent::from_bytes(&unknown).is_ok(),
        "the unknown-tag event seed must decode"
    );
    write_seed(root, "event", "unknown_tag", &unknown);

    // --- IRC: one valid IRCv3 line, tags and prefix included --------------
    write_seed(
        root,
        "irc_line",
        "valid_privmsg",
        b"@time=2026-01-01T00:00:00.000Z;msgid=seed :alice!a@host PRIVMSG #ovvc :hello world\r\n",
    );

    // --- courier: a bundling of one payload and one synthetic fragment ----
    let bundle = CourierBundle::new(
        BundleId([9u8; 16]),
        1_700_000_000_000,
        vec![CourierPayload::new(PayloadId(1), b"hello".to_vec()).unwrap()],
    )
    .unwrap();
    write_seed(
        root,
        "courier_fragment",
        "valid_bundle",
        &bundle.encode().unwrap(),
    );

    let mut fragment = Vec::new();
    fragment.extend_from_slice(&[9u8; 16]); // bundle id
    fragment.extend_from_slice(&0u32.to_le_bytes()); // index
    fragment.extend_from_slice(&1u32.to_le_bytes()); // count
    fragment.extend_from_slice(b"hello");
    write_seed(root, "courier_fragment", "valid_fragment", &fragment);

    // --- IPC: one valid length-prefixed frame -----------------------------
    write_seed(
        root,
        "frame",
        "valid_ping",
        &encode_frame(&Frame::Ping(7)).unwrap(),
    );

    // --- existing targets -------------------------------------------------
    let body = ovvc_core::model::EventBody {
        version: EVENT_VERSION,
        guild_id,
        channel_id: Some(channel_id),
        author: identity.author_id(),
        seq: 1,
        lamport: 1,
        timestamp: 0,
        prev: None,
        kind: ovvc_core::model::EventKind::Message {
            body: "fuzz seed".to_string(),
        },
    };
    let signature = identity.sign_bytes(&body.signing_bytes().unwrap());
    let event = SignedEvent { body, signature };
    let event_bytes = event.to_bytes().unwrap();

    let announcement =
        Announcement::sign(&identity, vec!["/ip4/127.0.0.1/tcp/4001".to_string()], 3600).unwrap();
    write_seed(
        root,
        "fuzz_announcement",
        "valid_announcement",
        &announcement.encode().unwrap(),
    );

    let mut segment = Vec::new();
    segment.extend_from_slice(b"OVVCSG01");
    segment.extend_from_slice(&(event_bytes.len() as u32).to_le_bytes());
    segment.extend_from_slice(&event_bytes);
    write_seed(root, "fuzz_store_open", "valid_segment", &segment);

    let mut truncated = segment.clone();
    truncated.pop();
    write_seed(root, "fuzz_store_open", "truncated_record", &truncated);

    let mut zero_tail = segment.clone();
    zero_tail.extend_from_slice(&[0u8; 16]);
    write_seed(root, "fuzz_store_open", "zero_tail", &zero_tail);
}
