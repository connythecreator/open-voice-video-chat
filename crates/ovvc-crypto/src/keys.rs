//! X-Wing hybrid key agreement and the pairwise media KDF.

use ovvc_core::{AuthorId, CallId};
use subtle::ConstantTimeEq;
use x_wing::kem::{Encapsulate, KeyExport, Kem, TryDecapsulate};
use x_wing::{Ciphertext, DecapsulationKeyRejectNonContrib, EncapsulationKey, XWingKem};
use zeroize::Zeroize;

use crate::error::{CryptoError, Result};

/// BLAKE3 key-derivation context for every pairwise media key.
const KDF_CONTEXT: &str = "ovvc/media/v2";

/// BLAKE3 context for the public handshake transcript.
const TRANSCRIPT_CONTEXT: &str = "ovvc/media/transcript/v2";

/// BLAKE3 domain for the key-confirmation tag.
const CONFIRM_CONTEXT: &[u8] = b"ovvc/media/confirm/v2";

// The direction label is chosen from the canonically sorted author pair, not
// from "local" and "peer". Both sides therefore derive the same two keys and
// simply assign them to opposite directions.
const DIRECTION_FIRST_TO_SECOND: &[u8] = b"ovvc/media/dir/v2/first-to-second";
const DIRECTION_SECOND_TO_FIRST: &[u8] = b"ovvc/media/dir/v2/second-to-first";

/// Encapsulation key length on the wire.
pub const ENCAPSULATION_KEY_BYTES: usize = x_wing::ENCAPSULATION_KEY_SIZE;

/// KEM ciphertext length on the wire.
pub const CIPHERTEXT_BYTES: usize = x_wing::CIPHERTEXT_SIZE;

/// Shared secret and directional key length.
pub const SHARED_SECRET_BYTES: usize = 32;

/// An ephemeral X-Wing keypair for one call epoch.
///
/// Call members generate one of these, publish [`encapsulation_key`](Self::encapsulation_key)
/// in a signed control frame, and keep the 32-byte decapsulation seed. The
/// seed is zeroized when the value is dropped.
pub struct MediaKeypair {
    secret: [u8; SHARED_SECRET_BYTES],
    public: Vec<u8>,
}

impl MediaKeypair {
    /// Generate a fresh X-Wing keypair from the operating system RNG.
    pub fn generate() -> Self {
        let (decapsulation, encapsulation) = XWingKem::generate_keypair();
        let public = encapsulation.to_bytes().as_slice().to_vec();
        let mut secret = [0u8; SHARED_SECRET_BYTES];
        secret.copy_from_slice(decapsulation.as_bytes());
        Self { secret, public }
    }

    /// The 1216-byte encapsulation key to publish in a signed control frame.
    pub fn encapsulation_key(&self) -> &[u8] {
        &self.public
    }

    /// Decapsulate a peer's ciphertext with the local seed.
    ///
    /// The rejecting decapsulation key is used, so a low-order X25519
    /// component is refused rather than mixed into the shared secret.
    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; SHARED_SECRET_BYTES]> {
        let ciphertext =
            Ciphertext::try_from(ciphertext).map_err(|_| CryptoError::InvalidKey)?;
        let key = DecapsulationKeyRejectNonContrib::from(self.secret);
        let shared = key
            .try_decapsulate(&ciphertext)
            .map_err(|_| CryptoError::InvalidKey)?;
        let mut bytes = [0u8; SHARED_SECRET_BYTES];
        bytes.copy_from_slice(shared.as_slice());
        Ok(bytes)
    }
}

impl Drop for MediaKeypair {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// The two directional AEAD keys shared with one peer.
///
/// The fields are private so a caller cannot mix up send and receive keys.
/// Dropping the value zeroizes both arrays.
pub struct PairwiseKeys {
    send: [u8; SHARED_SECRET_BYTES],
    recv: [u8; SHARED_SECRET_BYTES],
}

impl PairwiseKeys {
    /// Copy the keys out for [`crate::MediaCipher`].
    pub(crate) fn into_keys(self) -> ([u8; SHARED_SECRET_BYTES], [u8; SHARED_SECRET_BYTES]) {
        (self.send, self.recv)
    }

    /// Copy the directional keys without consuming them.
    pub(crate) fn copies(&self) -> ([u8; SHARED_SECRET_BYTES], [u8; SHARED_SECRET_BYTES]) {
        (self.send, self.recv)
    }

    /// Rebuild a pair from two directional keys.
    pub(crate) fn from_keys(
        send: [u8; SHARED_SECRET_BYTES],
        recv: [u8; SHARED_SECRET_BYTES],
    ) -> Self {
        Self { send, recv }
    }
}

impl Drop for PairwiseKeys {
    fn drop(&mut self) {
        self.send.zeroize();
        self.recv.zeroize();
    }
}

/// Encapsulate a shared secret to a peer's encapsulation key.
///
/// The returned ciphertext is the public KEM message for the control frame.
/// The shared secret is zeroized by the caller after the directional keys are
/// derived.
pub fn encapsulate_to(
    peer_encapsulation_key: &[u8],
) -> Result<(Vec<u8>, [u8; SHARED_SECRET_BYTES])> {
    if peer_encapsulation_key.len() != ENCAPSULATION_KEY_BYTES {
        return Err(CryptoError::InvalidKey);
    }
    let peer = EncapsulationKey::try_from(peer_encapsulation_key)
        .map_err(|_| CryptoError::InvalidKey)?;
    let (ciphertext, shared) = peer.encapsulate();
    let mut secret = [0u8; SHARED_SECRET_BYTES];
    secret.copy_from_slice(shared.as_slice());
    Ok((ciphertext.as_slice().to_vec(), secret))
}

/// Derive the send and receive keys shared with `peer_author`.
///
/// Both sides must pass the same call id, epoch, encapsulation keys and
/// ciphertext. The authors are sorted bytewise before they enter the
/// transcript, and the direction labels are relative to that sorted order, so
/// one side's send key is exactly the other side's receive key.
///
/// The peer encapsulation key must come from a control frame whose signature
/// has already been verified against `peer_author`.
// Every argument is an input to the transcript, so keeping them explicit is
// clearer than a context struct that would be built and thrown away per call.
#[allow(clippy::too_many_arguments)]
pub fn derive_pairwise(
    local_author: AuthorId,
    peer_author: AuthorId,
    local_encapsulation_key: &[u8],
    peer_encapsulation_key: &[u8],
    shared_secret: &[u8; SHARED_SECRET_BYTES],
    ciphertext: &[u8],
    call_id: CallId,
    epoch: u32,
) -> Result<(PairwiseKeys, [u8; SHARED_SECRET_BYTES])> {
    if local_encapsulation_key.len() != ENCAPSULATION_KEY_BYTES
        || peer_encapsulation_key.len() != ENCAPSULATION_KEY_BYTES
        || ciphertext.len() != CIPHERTEXT_BYTES
    {
        return Err(CryptoError::InvalidKey);
    }

    let local_is_first = local_author.as_bytes() <= peer_author.as_bytes();
    let (first, second, first_ek, second_ek) = if local_is_first {
        (
            local_author.as_bytes(),
            peer_author.as_bytes(),
            local_encapsulation_key,
            peer_encapsulation_key,
        )
    } else {
        (
            peer_author.as_bytes(),
            local_author.as_bytes(),
            peer_encapsulation_key,
            local_encapsulation_key,
        )
    };

    let transcript = build_transcript(
        &call_id,
        epoch,
        first,
        second,
        first_ek,
        second_ek,
        ciphertext,
    );
    let first_direction = derive_direction(
        shared_secret,
        &transcript,
        DIRECTION_FIRST_TO_SECOND,
    );
    let second_direction = derive_direction(
        shared_secret,
        &transcript,
        DIRECTION_SECOND_TO_FIRST,
    );

    let keys = if local_is_first {
        PairwiseKeys {
            send: first_direction,
            recv: second_direction,
        }
    } else {
        PairwiseKeys {
            send: second_direction,
            recv: first_direction,
        }
    };
    Ok((keys, transcript))
}

/// Build the key-confirmation tag a sender sends to one peer.
///
/// The sender direction is part of the input, so the two directions produce
/// different tags and a reflected frame cannot confirm the peer.
pub fn confirmation_tag(
    shared_secret: &[u8; SHARED_SECRET_BYTES],
    transcript: &[u8; SHARED_SECRET_BYTES],
    sender_is_first: bool,
) -> [u8; SHARED_SECRET_BYTES] {
    let direction = if sender_is_first {
        DIRECTION_FIRST_TO_SECOND
    } else {
        DIRECTION_SECOND_TO_FIRST
    };
    let mut input = Vec::with_capacity(CONFIRM_CONTEXT.len() + 32 + direction.len());
    input.extend_from_slice(CONFIRM_CONTEXT);
    input.extend_from_slice(transcript);
    input.extend_from_slice(direction);
    let hash = blake3::keyed_hash(shared_secret, &input);
    let mut tag = [0u8; SHARED_SECRET_BYTES];
    tag.copy_from_slice(hash.as_bytes());
    input.zeroize();
    tag
}

/// Compare a received confirmation tag in constant time.
pub fn confirmation_matches(
    expected: &[u8; SHARED_SECRET_BYTES],
    actual: &[u8; SHARED_SECRET_BYTES],
) -> bool {
    expected.as_slice().ct_eq(actual.as_slice()).into()
}

/// Build the public transcript bound into every key and confirmation tag.
fn build_transcript(
    call_id: &CallId,
    epoch: u32,
    first: &[u8; 32],
    second: &[u8; 32],
    first_ek: &[u8],
    second_ek: &[u8],
    ciphertext: &[u8],
) -> [u8; SHARED_SECRET_BYTES] {
    let mut material = Vec::with_capacity(
        16 + 4 + 32 + 32 + ENCAPSULATION_KEY_BYTES * 2 + CIPHERTEXT_BYTES,
    );
    material.extend_from_slice(&call_id.0);
    material.extend_from_slice(&epoch.to_be_bytes());
    material.extend_from_slice(first);
    material.extend_from_slice(second);
    material.extend_from_slice(first_ek);
    material.extend_from_slice(second_ek);
    material.extend_from_slice(ciphertext);
    let transcript = blake3::derive_key(TRANSCRIPT_CONTEXT, &material);
    material.zeroize();
    transcript
}

/// BLAKE3 `derive_key` over `shared || transcript || direction`.
fn derive_direction(
    shared: &[u8; SHARED_SECRET_BYTES],
    transcript: &[u8; SHARED_SECRET_BYTES],
    direction: &[u8],
) -> [u8; SHARED_SECRET_BYTES] {
    let mut material = Vec::with_capacity(32 + 32 + direction.len());
    material.extend_from_slice(shared);
    material.extend_from_slice(transcript);
    material.extend_from_slice(direction);
    let key = blake3::derive_key(KDF_CONTEXT, &material);
    material.zeroize();
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use x_wing::kem::{Decapsulate, KeyExport};

    fn author(index: u8) -> AuthorId {
        AuthorId([index; 32])
    }

    fn call_id() -> CallId {
        CallId([7; 16])
    }

    fn pair() -> (
        MediaKeypair,
        MediaKeypair,
        Vec<u8>,
        [u8; SHARED_SECRET_BYTES],
        [u8; SHARED_SECRET_BYTES],
    ) {
        let a = MediaKeypair::generate();
        let b = MediaKeypair::generate();
        let (ciphertext, shared_a) = encapsulate_to(b.encapsulation_key()).expect("encapsulate");
        let shared_b = b.decapsulate(&ciphertext).expect("decapsulate");
        (a, b, ciphertext, shared_a, shared_b)
    }

    #[test]
    fn x_wing_constants_and_round_trip() {
        assert_eq!(ENCAPSULATION_KEY_BYTES, 1216);
        assert_eq!(CIPHERTEXT_BYTES, 1120);
        assert_eq!(SHARED_SECRET_BYTES, 32);

        let (decapsulation, encapsulation) = XWingKem::generate_keypair();
        let (ciphertext, sender_secret) = encapsulation.encapsulate();
        let receiver_secret = decapsulation.decapsulate(&ciphertext);

        assert_eq!(sender_secret.as_slice(), receiver_secret.as_slice());
        assert_eq!(sender_secret.as_slice().len(), 32);
        assert_eq!(ciphertext.as_slice().len(), 1120);
        assert_eq!(encapsulation.to_bytes().as_slice().len(), 1216);
        assert_eq!(decapsulation.to_bytes().as_slice().len(), 32);

        // The rejecting wrapper accepts a normal contributory ciphertext and
        // derives the same secret.
        let seed = *decapsulation.as_bytes();
        let rejecting = DecapsulationKeyRejectNonContrib::from(seed);
        let wrapper_secret = rejecting
            .try_decapsulate(&ciphertext)
            .expect("a normal X25519 component is contributory");
        assert_eq!(wrapper_secret.as_slice(), sender_secret.as_slice());
    }

    #[test]
    fn the_hybrid_shared_secret_agrees_and_the_keys_are_directional() {
        let a = author(1);
        let b = author(2);
        let (keypair_a, keypair_b, ciphertext, shared_a, shared_b) = pair();
        assert_eq!(shared_a, shared_b);

        let (keys_a, transcript_a) = derive_pairwise(
            a,
            b,
            keypair_a.encapsulation_key(),
            keypair_b.encapsulation_key(),
            &shared_a,
            &ciphertext,
            call_id(),
            1,
        )
        .expect("a");
        let (keys_b, transcript_b) = derive_pairwise(
            b,
            a,
            keypair_b.encapsulation_key(),
            keypair_a.encapsulation_key(),
            &shared_b,
            &ciphertext,
            call_id(),
            1,
        )
        .expect("b");

        assert_eq!(transcript_a, transcript_b);
        let (a_send, a_recv) = keys_a.copies();
        let (b_send, b_recv) = keys_b.copies();
        assert_eq!(a_send, b_recv, "one side's send is the other's receive");
        assert_eq!(a_recv, b_send);
        assert_ne!(a_send, b_send, "directions derive different keys");

        let tag_a = confirmation_tag(&shared_a, &transcript_a, true);
        let tag_b = confirmation_tag(&shared_b, &transcript_b, false);
        assert_ne!(tag_a, tag_b, "the sender direction separates the tags");
        assert!(confirmation_matches(&tag_a, &tag_a));
        assert!(!confirmation_matches(&tag_a, &tag_b));
    }

    #[test]
    fn the_transcript_binds_the_call_epoch_authors_keys_and_ciphertext() {
        let a = author(1);
        let b = author(2);
        let (keypair_a, keypair_b, ciphertext, shared, _) = pair();
        let (_, baseline) = derive_pairwise(
            a,
            b,
            keypair_a.encapsulation_key(),
            keypair_b.encapsulation_key(),
            &shared,
            &ciphertext,
            call_id(),
            1,
        )
        .expect("baseline");

        let (_, wrong_call) = derive_pairwise(
            a,
            b,
            keypair_a.encapsulation_key(),
            keypair_b.encapsulation_key(),
            &shared,
            &ciphertext,
            CallId([8; 16]),
            1,
        )
        .expect("call");
        assert_ne!(baseline, wrong_call);

        let (_, wrong_epoch) = derive_pairwise(
            a,
            b,
            keypair_a.encapsulation_key(),
            keypair_b.encapsulation_key(),
            &shared,
            &ciphertext,
            call_id(),
            2,
        )
        .expect("epoch");
        assert_ne!(baseline, wrong_epoch);

        let (_, swapped_keys) = derive_pairwise(
            a,
            b,
            keypair_b.encapsulation_key(),
            keypair_a.encapsulation_key(),
            &shared,
            &ciphertext,
            call_id(),
            1,
        )
        .expect("swapped");
        assert_ne!(baseline, swapped_keys);

        let mut mutated = ciphertext.clone();
        mutated[CIPHERTEXT_BYTES - 1] ^= 0x01;
        let (_, wrong_ciphertext) = derive_pairwise(
            a,
            b,
            keypair_a.encapsulation_key(),
            keypair_b.encapsulation_key(),
            &shared,
            &mutated,
            call_id(),
            1,
        )
        .expect("ciphertext");
        assert_ne!(baseline, wrong_ciphertext);
    }

    #[test]
    fn a_wrong_size_key_or_ciphertext_is_refused() {
        assert!(encapsulate_to(&[0u8; 10]).is_err());
        let keypair = MediaKeypair::generate();
        assert!(keypair.decapsulate(&[0u8; 10]).is_err());
        let (_a, _b, _ct, shared, _) = pair();
        assert!(
            derive_pairwise(
                author(1),
                author(2),
                &[0u8; 10],
                &[0u8; 10],
                &shared,
                &[0u8; 10],
                call_id(),
                1
            )
            .is_err()
        );
    }
}
