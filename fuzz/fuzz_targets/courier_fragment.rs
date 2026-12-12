#![no_main]

//! Fuzzes the courier bundle decoder, the fragment cutter and reassembly.
//!
//! A courier bundle is the store-and-forward unit a packet radio carries. Its
//! wire form declares payload lengths and a payload count, so `decode` is a
//! length-prefix trust boundary: it must never panic and must never allocate
//! more than the caps allow. Every bundle that decodes is re-encoded, cut into
//! fragments of an input-chosen size, and fed back through both the single
//! [`CourierReassembler`] and the multi-bundle [`CourierReceiver`].
//!
//! The same input is also read as a synthetic fragment header (16-byte bundle
//! id, little-endian index, little-endian count, then bytes) so the
//! index/count/checksum validation in `CourierReassembler::accept` is reached
//! even when the bytes are not a bundle.

use libfuzzer_sys::fuzz_target;
use ovvc_media::courier::{
    BundleId, CourierBundle, CourierFragment, CourierReassembler, CourierReceiver,
    MAX_BUNDLE_BYTES, MAX_FRAGMENT_BYTES, MAX_FRAGMENTS, MAX_PENDING_BUNDLES,
};

/// Keep one iteration cheap; the bundle decoder's own cap is larger.
const MAX_INPUT: usize = 256 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    // 1. Bundle decode -> re-encode -> cut -> reassemble.
    if let Ok(bundle) = CourierBundle::decode(data) {
        if let Ok(encoded) = bundle.encode() {
            assert!(
                encoded.len() <= MAX_BUNDLE_BYTES,
                "a decoded bundle must respect the bundle cap"
            );
            let _ = CourierBundle::decode(&encoded);
        }

        let size = 1 + (usize::from(data.first().copied().unwrap_or(0)) % MAX_FRAGMENT_BYTES);
        if let Ok(fragments) = bundle.fragment(size) {
            assert!(
                fragments.len() <= MAX_FRAGMENTS as usize,
                "the cutter must respect the fragment-count cap"
            );

            let mut reassembler = CourierReassembler::new(bundle.id);
            for fragment in &fragments {
                let _ = reassembler.accept(fragment.clone());
                assert!(reassembler.received() <= fragments.len());
            }
            if reassembler.is_complete() {
                let _ = reassembler.assemble();
            }

            let mut receiver = CourierReceiver::new();
            for fragment in fragments {
                let _ = receiver.accept(fragment);
                assert!(
                    receiver.pending() <= MAX_PENDING_BUNDLES,
                    "the receiver cap must hold"
                );
            }
            let _ = receiver.take_completed();
            let _ = receiver.duplicates();
        }
    }

    // 2. A synthetic fragment, so arbitrary index/count pairs reach
    //    `accept` without needing a well-formed bundle first.
    if data.len() >= 24 {
        let mut id = [0u8; 16];
        id.copy_from_slice(&data[..16]);
        let bundle_id = BundleId(id);
        let index = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
        let count = u32::from_le_bytes([data[20], data[21], data[22], data[23]]);
        let bytes: Vec<u8> = data[24..]
            .iter()
            .copied()
            .take(MAX_FRAGMENT_BYTES)
            .collect();
        let fragment = CourierFragment::new(bundle_id, index, count, bytes);

        let mut reassembler = CourierReassembler::new(bundle_id);
        let _ = reassembler.accept(fragment.clone());
        let _ = reassembler.assemble();

        let mut receiver = CourierReceiver::new();
        let _ = receiver.accept(fragment);
        let _ = receiver.take_completed();
    }
});
