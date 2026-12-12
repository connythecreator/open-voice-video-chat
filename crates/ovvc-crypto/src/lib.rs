//! Per-call end-to-end media encryption for ovvc.
//!
//! Every call member generates an ephemeral X-Wing keypair ([`MediaKeypair`],
//! X25519 plus ML-KEM-768) and publishes the 1216-byte encapsulation key in a
//! signed control frame. One side encapsulates a ciphertext to the other, and
//! each side derives a pair of directional keys ([`derive_pairwise`]) from the
//! shared secret and a transcript of the call, epoch, authors, encapsulation
//! keys and ciphertext. Media is sealed with ChaCha20-Poly1305 under one key
//! per direction, a per-direction counter and an epoch, and is accepted only
//! after the peer's key-confirmation tag verifies.
//!
//! The wire format is:
//!
//! ```text
//! epoch u32 BE | counter u64 BE | ciphertext | tag (16 bytes)
//! ```
//!
//! The 12-byte header doubles as the AEAD nonce, so the nonce is never sent
//! twice as long as the send counter never repeats. A [`ReplayWindow`] per
//! incoming direction rejects duplicates and counters that fall out of a
//! 64-counter window while still accepting reordering inside it.
//!
//! [`MediaKeyring`] is the convenience layer for a whole call: it owns the
//! local keypair and one cipher per peer, and supports epoch rotation.
//!
//! # Trust boundary
//!
//! This crate performs no *media-frame* signature verification. The caller must
//! verify that the control frame carrying a peer's public key was signed by
//! that peer's [`AuthorId`](ovvc_core::AuthorId) before passing the key to
//! [`MediaKeyring::install_peer_key`].
//!
//! The hybrid signature envelope and both backends live in
//! [`ovvc_core::signature`] and are re-exported here. They moved down a layer so
//! the event log in `ovvc-core` can sign and verify events without a dependency
//! on this crate. `ovvc-core` now signs new events with the hybrid envelope;
//! invites and control frames still use Ed25519 only. An event is only as
//! post-quantum-authentic as the binding of its ML-DSA-65 key to its
//! [`AuthorId`](ovvc_core::AuthorId), which is discussed in
//! `docs/superpowers/specs/2026-12-11-pq-signatures.md`.
//!
//! # Limits
//!
//! * Keys are per epoch, not a full ratchet: [`MediaKeyring::adopt_hub`] gives
//!   forward secrecy for the old epoch but there is no per-message ratchet.
//! * The `x-wing` 0.1.1 crate has not been independently audited. The version
//!   is pinned and `hazmat` is not enabled in release builds.
//! * BLAKE3's internal hasher state and `derive_key`'s internal copy of the
//!   key material are not zeroized by the dependency; the material buffer and
//!   the pairwise key arrays this crate owns are.
//! * A peer must confirm the derived key before media is accepted. A lost
//!   confirmation retries at the caller, not inside this crate.

mod cipher;
mod error;
mod keyring;
mod keys;
mod replay;
mod stream;
mod topology;

pub use cipher::MediaCipher;
pub use error::{CryptoError, Result};
pub use keyring::MediaKeyring;
pub use keys::{
    CIPHERTEXT_BYTES, ENCAPSULATION_KEY_BYTES, MediaKeypair, PairwiseKeys, SHARED_SECRET_BYTES,
    confirmation_matches, confirmation_tag, derive_pairwise, encapsulate_to,
};
pub use ovvc_core::signature::{
    ED25519_SIGNATURE_BYTES, HybridKeypair, HybridPublicKey, HybridSignature, HybridSigner,
    HybridVerifier, MAX_HYBRID_SIGNATURE_BYTES, MAX_SIGNATURE_PARTS, ML_DSA65_PUBLIC_KEY_BYTES,
    ML_DSA65_SIGNATURE_BYTES, SIGNATURE_ENVELOPE_VERSION, SignatureError, SignaturePart,
    SignatureResult, SignatureScheme, available_schemes, scheme_available, sign_hybrid,
    verify_hybrid, verify_ml_dsa65_encoded,
};
pub use replay::{REPLAY_WINDOW_BITS, ReplayWindow};
pub use stream::{
    PacketReplay, STREAM_KEY_BYTES, STREAM_NONCE_BYTES, STREAM_TAG_BYTES, StreamSealer,
};
pub use topology::KeyTopology;

/// Version of the media key schedule and wire format.
///
/// Version 2 is the X-Wing hybrid KEM with the transcript-bound key
/// derivation and explicit confirmation.
pub const MEDIA_KEY_VERSION: u8 = 2;

/// Size of the ChaCha20-Poly1305 nonce, which is the wire header.
pub const NONCE_BYTES: usize = 12;

/// Size of the Poly1305 authentication tag appended to the ciphertext.
pub const TAG_BYTES: usize = 16;

/// Size of the wire header: epoch `u32` big-endian and counter `u64` big-endian.
pub const HEADER_BYTES: usize = 12;

/// Bytes a wire payload adds to its plaintext: header plus tag.
///
/// A caller whose transport limit is `N` can carry a plaintext of at most
/// `N - WIRE_OVERHEAD_BYTES`.
pub const WIRE_OVERHEAD_BYTES: usize = HEADER_BYTES + TAG_BYTES;

/// Largest plaintext a single media frame may carry.
///
/// The limit is the one the encoder and the RTC transport enforce, so a frame
/// they accept is never refused here. The sealed payload is
/// [`MAX_CIPHERTEXT_BYTES`], which must still fit in one `MediaPacket` on the
/// libp2p path.
pub const MAX_PLAINTEXT_BYTES: usize = ovvc_core::MAX_MEDIA_PLAINTEXT_BYTES;

/// Largest plaintext a single **video** access unit may carry.
///
/// A video access unit is a whole frame, far larger than an audio packet, and
/// the RTC path lets str0m fragment it into RTP packets. Audio keeps the
/// smaller [`MAX_PLAINTEXT_BYTES`] bound. The limit is owned by core so the
/// custom packetiser's reassembler enforces the same one.
pub const MAX_VIDEO_PLAINTEXT_BYTES: usize = ovvc_core::MAX_VIDEO_FRAME_BYTES;

/// Largest complete wire payload: `HEADER_BYTES + MAX_PLAINTEXT_BYTES + TAG_BYTES`.
pub const MAX_CIPHERTEXT_BYTES: usize = HEADER_BYTES + MAX_PLAINTEXT_BYTES + TAG_BYTES;

// The nonce is the header, and both are one `u32` plus one `u64`.
const _: () = assert!(NONCE_BYTES == HEADER_BYTES);
const _: () = assert!(MEDIA_KEY_VERSION == 2);
const _: () = assert!(NONCE_BYTES == 12);
const _: () = assert!(TAG_BYTES == 16);
const _: () = assert!(MAX_PLAINTEXT_BYTES == 1200);
const _: () = assert!(WIRE_OVERHEAD_BYTES == ovvc_core::MEDIA_WIRE_OVERHEAD_BYTES);
const _: () = assert!(MAX_CIPHERTEXT_BYTES == ovvc_core::MAX_MEDIA_PACKET_BYTES);
