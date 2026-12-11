//! Hybrid signature envelope for ovvc events and control frames.
//!
//! # No post-quantum signature is produced or verified yet
//!
//! This module declares ML-DSA-65 ([`SignatureScheme::MlDsa65`]) but does not
//! implement it. [`available_schemes`] returns only
//! [`SignatureScheme::Ed25519`], [`sign_hybrid`] emits only Ed25519, and
//! [`verify_hybrid`] refuses an ML-DSA-65 part with
//! `signature scheme unavailable: ml-dsa-65`. There is no fallback that
//! pretends a post-quantum signature exists: an empty, all-zero or dummy part
//! is rejected as an empty part or as an invalid signature.
//!
//! The layer exists so that the ML-DSA-65 part can be added later without a
//! second wire change. The envelope is already versioned and length-delimited,
//! so a future build can carry two parts while today's build refuses the
//! post-quantum part instead of silently trusting it.
//!
//! # Envelope
//!
//! ```text
//! version u8 (= 1) | part count u8 | part*
//! part := scheme id u8 | body length u16 BE | body
//! ```
//!
//! The encoding is canonical: one version byte, one part count, then each part
//! in the order the signature was built. A decoder rejects an unknown scheme
//! id, a duplicate scheme, an empty part, an over-long envelope, a truncated
//! envelope and trailing bytes. Parts are length-delimited rather than inferred
//! from a scheme-specific size, so adding ML-DSA-65 does not move any earlier
//! byte on the wire.
//!
//! # Verification
//!
//! [`verify_hybrid`] verifies **every** declared part. A signature with no
//! parts, a duplicate part, an unavailable scheme or an unknown scheme is
//! refused. Ed25519 uses `ed25519-dalek`'s `verify_strict`; this module does
//! not implement or reimplement the primitive and does not branch on secret
//! key bytes.

use ed25519_dalek::{Signature as DalekSignature, Signer, SigningKey, VerifyingKey};
use thiserror::Error;

/// Version byte of the hybrid signature envelope.
///
/// This is the envelope version, independent of the event or control version
/// that carries it. A future incompatible envelope must use a new byte.
pub const SIGNATURE_ENVELOPE_VERSION: u8 = 1;

/// Largest number of parts a hybrid signature may declare.
pub const MAX_SIGNATURE_PARTS: usize = 8;

/// Largest complete envelope accepted by [`HybridSignature::decode`].
///
/// Ed25519 is 64 bytes and ML-DSA-65 is 3309 bytes, so a future two-part
/// envelope is a little over 3 KiB. The limit leaves room for more schemes
/// without letting a hostile frame allocate without bound.
pub const MAX_HYBRID_SIGNATURE_BYTES: usize = 16 * 1024;

/// Length of an Ed25519 signature body.
pub const ED25519_SIGNATURE_BYTES: usize = 64;

/// A signature scheme named by a hybrid signature part.
///
/// The numeric ids are part of the wire format and never change. A scheme can
/// be *declared* without being *available*; see [`scheme_available`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureScheme {
    /// Ed25519, the classical signature used by event and identity today.
    Ed25519 = 1,
    /// ML-DSA-65 (FIPS 204). Declared here but **not implemented**; no part
    /// with this id is produced or verified by this build.
    MlDsa65 = 2,
}

impl SignatureScheme {
    /// Stable wire id of the scheme.
    pub const fn id(self) -> u8 {
        self as u8
    }

    /// Stable lowercase name, used in errors and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::MlDsa65 => "ml-dsa-65",
        }
    }

    /// Decode a stable wire id. `None` means the id is unknown to this version.
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Ed25519),
            2 => Some(Self::MlDsa65),
            _ => None,
        }
    }
}

impl std::fmt::Display for SignatureScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One scheme-specific signature body inside a [`HybridSignature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignaturePart {
    /// Scheme that produced `bytes`.
    pub scheme: SignatureScheme,
    /// Detached signature bytes. Never empty; the decoder and verifier reject
    /// an empty body.
    pub bytes: Vec<u8>,
}

/// A signature made of one or more scheme-specific parts.
///
/// Today [`sign_hybrid`] builds exactly one Ed25519 part. The type and its
/// envelope are already shaped for `[Ed25519, MlDsa65]`, but this build
/// refuses the ML-DSA-65 part during verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridSignature {
    /// Parts in encoding order. May be built by hand to represent a future
    /// hybrid; verification then decides whether the parts are usable.
    pub parts: Vec<SignaturePart>,
}

impl HybridSignature {
    /// Wrap an existing list of parts.
    ///
    /// Construction is infallible so a future hybrid can be decoded or built
    /// before a backend exists. [`verify_hybrid`] performs the availability,
    /// duplicate and emptiness checks.
    pub fn new(parts: Vec<SignaturePart>) -> Self {
        Self { parts }
    }

    /// Borrow the parts.
    pub fn parts(&self) -> &[SignaturePart] {
        &self.parts
    }

    /// Look up a part by scheme, if present.
    pub fn part(&self, scheme: SignatureScheme) -> Option<&[u8]> {
        self.parts
            .iter()
            .find(|part| part.scheme == scheme)
            .map(|part| part.bytes.as_slice())
    }

    /// Encode the canonical, length-delimited envelope.
    ///
    /// Refuses an empty part list, a duplicate scheme, an empty part, a part
    /// larger than `u16::MAX` bytes and an envelope over
    /// [`MAX_HYBRID_SIGNATURE_BYTES`].
    pub fn encode(&self) -> SignatureResult<Vec<u8>> {
        if self.parts.is_empty() {
            return Err(SignatureError::Empty);
        }
        if self.parts.len() > MAX_SIGNATURE_PARTS {
            return Err(SignatureError::TooLarge);
        }

        let mut out = Vec::new();
        out.push(SIGNATURE_ENVELOPE_VERSION);
        out.push(self.parts.len() as u8);

        let mut seen = 0u16;
        for part in &self.parts {
            let bit = 1u16 << part.scheme.id();
            if seen & bit != 0 {
                return Err(SignatureError::DuplicateScheme(part.scheme));
            }
            seen |= bit;

            if part.bytes.is_empty() {
                return Err(SignatureError::EmptyPart(part.scheme));
            }
            let len = u16::try_from(part.bytes.len())
                .map_err(|_| SignatureError::PartTooLarge(part.scheme))?;

            out.push(part.scheme.id());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&part.bytes);

            if out.len() > MAX_HYBRID_SIGNATURE_BYTES {
                return Err(SignatureError::TooLarge);
            }
        }

        Ok(out)
    }

    /// Decode a canonical envelope.
    ///
    /// Rejects an unknown envelope version, an unknown scheme id, a duplicate
    /// scheme, an empty part list, an empty part, an over-long envelope, a
    /// truncated envelope and trailing bytes.
    pub fn decode(bytes: &[u8]) -> SignatureResult<Self> {
        if bytes.len() > MAX_HYBRID_SIGNATURE_BYTES {
            return Err(SignatureError::TooLarge);
        }

        let mut reader = Reader { bytes, pos: 0 };
        let version = reader.u8()?;
        if version != SIGNATURE_ENVELOPE_VERSION {
            return Err(SignatureError::UnsupportedVersion(version));
        }

        let count = reader.u8()? as usize;
        if count == 0 {
            return Err(SignatureError::Empty);
        }
        if count > MAX_SIGNATURE_PARTS {
            return Err(SignatureError::TooLarge);
        }

        let mut parts = Vec::with_capacity(count);
        let mut seen = 0u16;
        for _ in 0..count {
            let scheme_id = reader.u8()?;
            let scheme = SignatureScheme::from_id(scheme_id)
                .ok_or(SignatureError::UnknownScheme(scheme_id))?;

            let bit = 1u16 << scheme.id();
            if seen & bit != 0 {
                return Err(SignatureError::DuplicateScheme(scheme));
            }
            seen |= bit;

            let len = reader.u16()? as usize;
            if len == 0 {
                return Err(SignatureError::EmptyPart(scheme));
            }
            let body = reader.take(len)?;
            parts.push(SignaturePart {
                scheme,
                bytes: body.to_vec(),
            });
        }

        if reader.pos != bytes.len() {
            return Err(SignatureError::TrailingBytes);
        }

        Ok(Self { parts })
    }
}

/// Schemes this build can actually sign and verify.
///
/// Exactly `[Ed25519]` today. The returned slice is stable for the life of the
/// process and follows scheme-id order.
pub fn available_schemes() -> &'static [SignatureScheme] {
    const AVAILABLE: &[SignatureScheme] = &[SignatureScheme::Ed25519];
    AVAILABLE
}

/// Refuse a scheme that is declared but not implemented in this build.
///
/// Ed25519 succeeds. ML-DSA-65 fails with the stable message
/// `signature scheme unavailable: ml-dsa-65`. An unknown scheme cannot be
/// named by [`SignatureScheme`] at all and is rejected by the envelope decoder
/// as `unknown signature scheme id: <id>`.
pub fn scheme_available(scheme: SignatureScheme) -> SignatureResult<()> {
    match scheme {
        SignatureScheme::Ed25519 => Ok(()),
        SignatureScheme::MlDsa65 => Err(SignatureError::SchemeUnavailable(scheme)),
    }
}

/// Sign `message` with exactly the schemes in [`available_schemes`].
///
/// This build produces one Ed25519 part and nothing else. It does not fabricate
/// an ML-DSA-65 part.
pub fn sign_hybrid(signing_key: &SigningKey, message: &[u8]) -> HybridSignature {
    let mut parts = Vec::with_capacity(available_schemes().len());
    for scheme in available_schemes() {
        match scheme {
            SignatureScheme::Ed25519 => parts.push(SignaturePart {
                scheme: *scheme,
                bytes: signing_key.sign(message).to_bytes().to_vec(),
            }),
            SignatureScheme::MlDsa65 => {
                // available_schemes() lists only implemented schemes.
                unreachable!("ML-DSA-65 is declared but unavailable")
            }
        }
    }
    HybridSignature { parts }
}

/// Verify every part of a hybrid signature.
///
/// Rejects an empty part list, more parts than [`MAX_SIGNATURE_PARTS`], a
/// duplicate scheme, an empty part, an unknown scheme (through the scheme
/// availability check) and an unavailable scheme. Every available part must
/// verify; a single bad part fails the whole signature.
///
/// Ed25519 is verified with `ed25519-dalek`'s `verify_strict` on the full
/// 64-byte body. The verification does not branch on secret key bytes.
pub fn verify_hybrid(
    public_key: &VerifyingKey,
    message: &[u8],
    signature: &HybridSignature,
) -> SignatureResult<()> {
    if signature.parts.is_empty() {
        return Err(SignatureError::Empty);
    }
    if signature.parts.len() > MAX_SIGNATURE_PARTS {
        return Err(SignatureError::TooLarge);
    }

    let mut seen = 0u16;
    for part in &signature.parts {
        let bit = 1u16 << part.scheme.id();
        if seen & bit != 0 {
            return Err(SignatureError::DuplicateScheme(part.scheme));
        }
        seen |= bit;

        if part.bytes.is_empty() {
            return Err(SignatureError::EmptyPart(part.scheme));
        }

        // Refuse a declared-but-unavailable scheme before touching its body.
        scheme_available(part.scheme)?;

        match part.scheme {
            SignatureScheme::Ed25519 => {
                let body: [u8; ED25519_SIGNATURE_BYTES] = part
                    .bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| SignatureError::MalformedPart(part.scheme))?;
                let signature = DalekSignature::from_bytes(&body);
                public_key
                    .verify_strict(message, &signature)
                    .map_err(|_| SignatureError::Invalid)?;
            }
            SignatureScheme::MlDsa65 => {
                return Err(SignatureError::SchemeUnavailable(part.scheme));
            }
        }
    }

    Ok(())
}

/// A signature envelope, availability or verification failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SignatureError {
    /// The envelope version is not one this build knows.
    #[error("unsupported hybrid signature version: {0}")]
    UnsupportedVersion(u8),

    /// A part named a scheme id that this version does not define.
    #[error("unknown signature scheme id: {0}")]
    UnknownScheme(u8),

    /// A scheme appears more than once in the envelope.
    #[error("duplicate signature scheme: {0}")]
    DuplicateScheme(SignatureScheme),

    /// The envelope declared no parts at all.
    #[error("hybrid signature has no parts")]
    Empty,

    /// A part declared a zero-length body.
    #[error("signature part is empty: {0}")]
    EmptyPart(SignatureScheme),

    /// The envelope or its part count exceeds a fixed limit.
    #[error("hybrid signature envelope is too large")]
    TooLarge,

    /// A single part body is larger than the `u16` length field can express.
    #[error("signature part is too large: {0}")]
    PartTooLarge(SignatureScheme),

    /// The input ended before every declared part was read.
    #[error("hybrid signature envelope is truncated")]
    Truncated,

    /// Bytes remained after the last declared part.
    #[error("hybrid signature envelope has trailing bytes")]
    TrailingBytes,

    /// A part body has the wrong length for its scheme.
    #[error("signature part has the wrong length: {0}")]
    MalformedPart(SignatureScheme),

    /// The signature did not verify against the message and public key.
    #[error("signature verification failed")]
    Invalid,

    /// A declared scheme has no implementation in this build.
    #[error("signature scheme unavailable: {0}")]
    SchemeUnavailable(SignatureScheme),
}

/// Convenience alias for signature results.
pub type SignatureResult<T> = std::result::Result<T, SignatureError>;

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> SignatureResult<u8> {
        let byte = *self.bytes.get(self.pos).ok_or(SignatureError::Truncated)?;
        self.pos += 1;
        Ok(byte)
    }

    fn u16(&mut self) -> SignatureResult<u16> {
        let high = self.u8()?;
        let low = self.u8()?;
        Ok(u16::from_be_bytes([high, low]))
    }

    fn take(&mut self, len: usize) -> SignatureResult<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or(SignatureError::Truncated)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(SignatureError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [7u8; 32];

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&SEED)
    }

    fn signed(message: &[u8]) -> HybridSignature {
        sign_hybrid(&signing_key(), message)
    }

    #[test]
    fn sign_then_verify_succeeds_and_a_changed_byte_fails() {
        let key = signing_key();
        let verifying = key.verifying_key();
        let message = b"ovvc hybrid signature test";
        let signature = sign_hybrid(&key, message);

        verify_hybrid(&verifying, message, &signature).expect("valid signature");
        assert_eq!(signature.parts.len(), 1);
        assert_eq!(signature.parts[0].scheme, SignatureScheme::Ed25519);
        assert_eq!(signature.parts[0].bytes.len(), ED25519_SIGNATURE_BYTES);

        let mut flipped_signature = signature.clone();
        flipped_signature.parts[0].bytes[0] ^= 0x01;
        assert_eq!(
            verify_hybrid(&verifying, message, &flipped_signature),
            Err(SignatureError::Invalid)
        );

        let mut flipped_message = message.to_vec();
        flipped_message[0] ^= 0x01;
        assert_eq!(
            verify_hybrid(&verifying, &flipped_message, &signature),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn only_ed25519_is_available_and_ml_dsa_is_refused_by_name() {
        assert_eq!(available_schemes(), &[SignatureScheme::Ed25519]);
        assert_eq!(scheme_available(SignatureScheme::Ed25519), Ok(()));

        let error = scheme_available(SignatureScheme::MlDsa65).expect_err("unavailable");
        assert_eq!(
            error,
            SignatureError::SchemeUnavailable(SignatureScheme::MlDsa65)
        );
        assert_eq!(error.to_string(), "signature scheme unavailable: ml-dsa-65");
    }

    #[test]
    fn canonical_envelope_round_trip_is_byte_identical() {
        let signature = signed(b"canonical envelope");
        let encoded = signature.encode().expect("encode");
        let decoded = HybridSignature::decode(&encoded).expect("decode");
        assert_eq!(decoded, signature);
        assert_eq!(decoded.encode().expect("re-encode"), encoded);
    }

    #[test]
    fn every_decoder_refusal_is_a_distinct_error() {
        // Version 1, no parts.
        assert_eq!(
            HybridSignature::decode(&[SIGNATURE_ENVELOPE_VERSION, 0]),
            Err(SignatureError::Empty)
        );

        // Two Ed25519 parts.
        let duplicate = [
            SIGNATURE_ENVELOPE_VERSION,
            2,
            SignatureScheme::Ed25519.id(),
            0,
            1,
            7,
            SignatureScheme::Ed25519.id(),
            0,
            1,
            8,
        ];
        assert_eq!(
            HybridSignature::decode(&duplicate),
            Err(SignatureError::DuplicateScheme(SignatureScheme::Ed25519))
        );

        // A scheme id this version does not define.
        let unknown = [SIGNATURE_ENVELOPE_VERSION, 1, 99, 0, 1, 7];
        assert_eq!(
            HybridSignature::decode(&unknown),
            Err(SignatureError::UnknownScheme(99))
        );

        // A part body shorter than its declared length.
        let truncated = [SIGNATURE_ENVELOPE_VERSION, 1, 1, 0, 64, 1, 2, 3];
        assert_eq!(
            HybridSignature::decode(&truncated),
            Err(SignatureError::Truncated)
        );

        // One valid part followed by a byte nobody claimed.
        let mut trailing = vec![SIGNATURE_ENVELOPE_VERSION, 1, 1, 0, 1, 7];
        trailing.push(9);
        assert_eq!(
            HybridSignature::decode(&trailing),
            Err(SignatureError::TrailingBytes)
        );

        let over_long = vec![0u8; MAX_HYBRID_SIGNATURE_BYTES + 1];
        assert_eq!(
            HybridSignature::decode(&over_long),
            Err(SignatureError::TooLarge)
        );

        // The refusals are different values, not one catch-all.
        let refusals = [
            SignatureError::Empty,
            SignatureError::DuplicateScheme(SignatureScheme::Ed25519),
            SignatureError::UnknownScheme(99),
            SignatureError::Truncated,
            SignatureError::TrailingBytes,
            SignatureError::TooLarge,
        ];
        for (index, left) in refusals.iter().enumerate() {
            for right in &refusals[index + 1..] {
                assert_ne!(left, right);
            }
        }
    }

    #[test]
    fn a_hand_built_hybrid_decodes_but_verify_refuses_the_pq_part() {
        let key = signing_key();
        let verifying = key.verifying_key();
        let message = b"hand-built hybrid";
        let ed25519 = sign_hybrid(&key, message);
        let hybrid = HybridSignature::new(vec![
            ed25519.parts[0].clone(),
            SignaturePart {
                scheme: SignatureScheme::MlDsa65,
                bytes: vec![0u8; 3309],
            },
        ]);

        let encoded = hybrid.encode().expect("the envelope can carry two parts");
        let decoded = HybridSignature::decode(&encoded).expect("the envelope decodes");
        assert_eq!(decoded, hybrid);
        assert_eq!(
            verify_hybrid(&verifying, message, &decoded),
            Err(SignatureError::SchemeUnavailable(SignatureScheme::MlDsa65))
        );

        // Signing this build can only produce the Ed25519 part.
        let produced = signed(message);
        assert_eq!(produced.parts.len(), 1);
        assert!(produced.part(SignatureScheme::MlDsa65).is_none());
    }

    #[test]
    fn encode_refuses_an_empty_or_duplicate_part_list() {
        assert_eq!(
            HybridSignature::new(Vec::new()).encode(),
            Err(SignatureError::Empty)
        );

        let duplicate = HybridSignature::new(vec![
            SignaturePart {
                scheme: SignatureScheme::Ed25519,
                bytes: vec![1u8; ED25519_SIGNATURE_BYTES],
            },
            SignaturePart {
                scheme: SignatureScheme::Ed25519,
                bytes: vec![2u8; ED25519_SIGNATURE_BYTES],
            },
        ]);
        assert_eq!(
            duplicate.encode(),
            Err(SignatureError::DuplicateScheme(SignatureScheme::Ed25519))
        );
    }
}
