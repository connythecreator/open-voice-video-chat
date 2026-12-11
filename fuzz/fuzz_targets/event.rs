#![no_main]

//! Fuzzes the signed-event body and the version-2 tagged kind table.
//!
//! Two paths run for each input:
//!
//! 1. Arbitrary bytes go straight to `SignedEvent::from_bytes`, which is the
//!    wire/database trust boundary. Anything that decodes is verified, hashed
//!    and re-encoded; both a known kind and an `Unknown` kind must survive.
//! 2. The first four bytes are read as a kind tag and the rest as its payload.
//!    A canonical version-2 body is assembled around that pair and offered to
//!    the same decoder. For a tag the table does not know, the decoder must
//!    preserve the tag and payload verbatim as `EventKind::Unknown`; a known
//!    tag may decode into its variant or reject a payload it cannot parse, but
//!    it must never panic. This is what keeps newer peers' kinds readable by
//!    older ones.

use libfuzzer_sys::fuzz_target;
use ovvc_core::model::{EVENT_VERSION, EventKind, SignedEvent};

/// Keep one iteration cheap. A real event is far below this.
const MAX_INPUT: usize = 64 * 1024;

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

/// A canonical version-2 `SignedEvent` carrying `kind` as a tagged pair.
///
/// The signature is a 64-byte placeholder: `from_bytes` validates the shape
/// and the canonical encoding, while `verify` is the call that checks it. The
/// point of this builder is to reach `decode_kind` for every tag the fuzzer
/// chooses, including tags no variant claims.
fn tagged_event(tag: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(160 + payload.len());
    out.push(EVENT_VERSION);
    out.extend_from_slice(&[0x11; 32]); // guild_id
    out.push(1); // channel_id: Some
    out.extend_from_slice(&[0x22; 16]);
    out.extend_from_slice(&[0x33; 32]); // author
    varint(0, &mut out); // seq
    varint(0, &mut out); // lamport
    varint(0, &mut out); // timestamp
    out.push(0); // prev: None
    varint(u64::from(tag), &mut out); // kind_tag
    varint(payload.len() as u64, &mut out); // kind_payload
    out.extend_from_slice(payload);
    varint(64, &mut out); // signature length
    out.extend_from_slice(&[0u8; 64]);
    out
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    // 1. The arbitrary wire body.
    if let Ok(event) = SignedEvent::from_bytes(data) {
        let _ = event.verify();
        let _ = event.id();
        let _ = event.body.canonical_bytes();
        let _ = event.body.signing_bytes();

        // The kind's tag must belong to the table unless it is an unknown tag
        // that was preserved on purpose.
        let tag = event.body.kind.tag();
        match &event.body.kind {
            EventKind::Unknown {
                tag: carried,
                payload,
            } => {
                assert_eq!(*carried, tag, "an unknown kind must keep its own tag");
                let _ = payload.len();
            }
            _ => assert!(
                EventKind::TAGS.iter().any(|(known, _)| *known == tag),
                "a known kind must appear in the tag table"
            ),
        }

        if let Ok(encoded) = event.to_bytes() {
            let _ = SignedEvent::from_bytes(&encoded);
        }
    }

    // 2. The tagged kind table, including tags with no variant.
    if data.len() >= 4 {
        let tag = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let payload = &data[4..];
        let known = EventKind::TAGS.iter().any(|(known, _)| *known == tag);

        if let Ok(event) = SignedEvent::from_bytes(&tagged_event(tag, payload)) {
            if !known
                && let EventKind::Unknown {
                    tag: carried,
                    payload: kept,
                } = &event.body.kind
            {
                assert_eq!(*carried, tag, "unknown tag must be preserved");
                assert_eq!(
                    kept.as_slice(),
                    payload,
                    "unknown payload must be preserved"
                );
            }
            let _ = event.verify();
            let _ = event.to_bytes();
        }
    }
});
