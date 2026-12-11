//! Hybrid signature envelope for ovvc events and control frames.
//!
//! # Both backends are real; event wiring is still pending
//!
//! This module produces and verifies Ed25519 and ML-DSA-65 (FIPS 204)
//! signatures. [`available_schemes`] returns `[Ed25519, MlDsa65]` and
//! [`HybridKeypair`] carries both signing keys. The envelope is unchanged from
//! the Ed25519-only pass: adding ML-DSA-65 did not move any earlier byte on the
//! wire.
//!
//! This module does **not** make event signatures post-quantum. `ovvc-core`
//! still signs events, identity and control frames with Ed25519 only. Carrying
//! the ML-DSA-65 verifying key and the second signature part through the
//! identity file, the event log and every verifier is the next lane. Do not
//! describe an event as post-quantum-signed until that wiring exists.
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
//! refused. A verifier that carries the post-quantum key also requires the
//! ML-DSA-65 part to be present; a verifier that does not carry it refuses an
//! ML-DSA-65 part with [`SignatureError::MissingVerifyingKey`]. Ed25519 uses
//! `ed25519-dalek`'s `verify_strict`; ML-DSA-65 uses the RustCrypto `ml-dsa`
//! crate. This module does not implement or reimplement either primitive and
//! does not branch on secret key bytes.

use ed25519_dalek::{Signature as DalekSignature, Signer as _, SigningKey, VerifyingKey};
use ml_dsa::{
    EncodedSignature, Keypair as _, MlDsa65, Seed as MlDsaSeed, Signature as MlDsaSignature,
    SignatureEncoding as _, Signer as _, SigningKey as MlDsaSigningKey, Verifier as _,
    VerifyingKey as MlDsaVerifyingKey,
};
use thiserror::Error;

/// Version byte of the hybrid signature envelope.
///
/// This is the envelope version, independent of the event or control version
/// that carries it. A future incompatible envelope must use a new byte. Adding
/// the ML-DSA-65 part did not change this byte.
pub const SIGNATURE_ENVELOPE_VERSION: u8 = 1;

/// Largest number of parts a hybrid signature may declare.
pub const MAX_SIGNATURE_PARTS: usize = 8;

/// Largest complete envelope accepted by [`HybridSignature::decode`].
///
/// Ed25519 is 64 bytes and ML-DSA-65 is 3309 bytes, so a two-part envelope is a
/// little over 3 KiB. The limit leaves room for more schemes without letting a
/// hostile frame allocate without bound.
pub const MAX_HYBRID_SIGNATURE_BYTES: usize = 16 * 1024;

/// Length of an Ed25519 signature body.
pub const ED25519_SIGNATURE_BYTES: usize = 64;

/// Length of an ML-DSA-65 public (verifying) key in its encoded form.
pub const ML_DSA65_PUBLIC_KEY_BYTES: usize = 1952;

/// Length of an ML-DSA-65 signature body.
pub const ML_DSA65_SIGNATURE_BYTES: usize = 3309;

/// Domain-separation context for deriving the ML-DSA-65 seed from the hybrid
/// seed.
const ML_DSA65_SEED_CONTEXT: &str = "ovvc hybrid signature ml-dsa-65 seed v1";

/// A signature scheme named by a hybrid signature part.
///
/// The numeric ids are part of the wire format and never change. A scheme can
/// be *declared* without being *available*; see [`scheme_available`]. This
/// build implements both declared schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureScheme {
    /// Ed25519, the classical signature used by event and identity today.
    Ed25519 = 1,
    /// ML-DSA-65 (FIPS 204), the post-quantum signature in the hybrid part.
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
/// [`sign_hybrid`] with a [`HybridKeypair`] builds one part per scheme in
/// [`available_schemes`] order, so `[Ed25519, MlDsa65]`. With a bare Ed25519
/// `SigningKey` it emits only the classical part, preserving the earlier
/// Ed25519-only caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridSignature {
    /// Parts in encoding order. May be built by hand to represent a hybrid;
    /// verification then decides whether the parts are usable.
    pub parts: Vec<SignaturePart>,
}

impl HybridSignature {
    /// Wrap an existing list of parts.
    ///
    /// Construction is infallible so a decoded or hand-built signature can be
    /// represented before it is verified. [`verify_hybrid`] performs the
    /// availability, duplicate, emptiness and completeness checks.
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

/// A hybrid signing keypair: one Ed25519 key and one ML-DSA-65 key.
///
/// The two halves are generated together and published together by
/// [`public`](Self::public). Use [`sign_hybrid`] with this type to produce a
/// two-part signature.
#[derive(Clone)]
pub struct HybridKeypair {
    /// Classical signing key, and the key `AuthorId` is currently derived from.
    pub ed25519: SigningKey,
    /// Post-quantum signing key (ML-DSA-65, FIPS 204).
    pub ml_dsa: MlDsaSigningKey<MlDsa65>,
}

impl HybridKeypair {
    /// Generate a fresh keypair from the system RNG.
    ///
    /// # Panics
    ///
    /// Panics if the system RNG fails. This is the same failure mode as the
    /// rest of the RustCrypto key generators.
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        ml_dsa::common::getrandom::fill(&mut seed).expect("system RNG unavailable");
        Self::from_seed(&seed)
    }

    /// Derive both halves deterministically from a single 32-byte seed.
    ///
    /// Ed25519 uses the seed directly, as `ed25519-dalek` expects. The
    /// ML-DSA-65 seed is derived from the same input with BLAKE3 and a fixed
    /// domain-separation string, so the two schemes never share raw key
    /// material. The same seed therefore always yields the same keypair.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let ml_dsa_seed: MlDsaSeed = blake3::derive_key(ML_DSA65_SEED_CONTEXT, seed).into();
        Self {
            ed25519: SigningKey::from_bytes(seed),
            ml_dsa: MlDsaSigningKey::from_seed(&ml_dsa_seed),
        }
    }

    /// The two verifying keys belonging to this keypair.
    pub fn public(&self) -> HybridPublicKey {
        HybridPublicKey {
            ed25519: self.ed25519.verifying_key(),
            ml_dsa: self.ml_dsa.verifying_key(),
        }
    }
}

/// The verifying halves of a [`HybridKeypair`].
#[derive(Clone, Debug, PartialEq)]
pub struct HybridPublicKey {
    /// Ed25519 verifying key.
    pub ed25519: VerifyingKey,
    /// ML-DSA-65 verifying key (encoded size [`ML_DSA65_PUBLIC_KEY_BYTES`]).
    pub ml_dsa: MlDsaVerifyingKey<MlDsa65>,
}

/// A key that can produce the parts of a hybrid signature.
///
/// Implemented for a bare Ed25519 [`SigningKey`] (classical-only, one part) and
/// for [`HybridKeypair`] (one part per scheme in [`available_schemes`] order).
pub trait HybridSigner {
    /// Produce signature parts in [`available_schemes`] order.
    fn sign_parts(&self, message: &[u8]) -> Vec<SignaturePart>;
}

impl HybridSigner for SigningKey {
    fn sign_parts(&self, message: &[u8]) -> Vec<SignaturePart> {
        vec![SignaturePart {
            scheme: SignatureScheme::Ed25519,
            bytes: self.sign(message).to_bytes().to_vec(),
        }]
    }
}

impl HybridSigner for HybridKeypair {
    fn sign_parts(&self, message: &[u8]) -> Vec<SignaturePart> {
        available_schemes()
            .iter()
            .map(|&scheme| match scheme {
                SignatureScheme::Ed25519 => SignaturePart {
                    scheme,
                    bytes: self.ed25519.sign(message).to_bytes().to_vec(),
                },
                SignatureScheme::MlDsa65 => SignaturePart {
                    scheme,
                    bytes: self.ml_dsa.sign(message).to_bytes().to_vec(),
                },
            })
            .collect()
    }
}

/// Schemes this build can actually sign and verify.
///
/// Exactly `[Ed25519, MlDsa65]`. Ed25519 stays first so every Ed25519 byte of
/// the earlier envelope is unchanged. The returned slice is stable for the life
/// of the process and follows scheme-id order.
pub fn available_schemes() -> &'static [SignatureScheme] {
    const AVAILABLE: &[SignatureScheme] = &[SignatureScheme::Ed25519, SignatureScheme::MlDsa65];
    AVAILABLE
}

/// Refuse a scheme that is declared but not implemented in this build.
///
/// Both declared schemes are implemented, so this is `Ok` for both. It remains
/// the single place a future declared-but-unimplemented scheme is refused; an
/// unknown id cannot be named by [`SignatureScheme`] and is rejected by the
/// envelope decoder as `unknown signature scheme id: <id>`.
pub fn scheme_available(scheme: SignatureScheme) -> SignatureResult<()> {
    match scheme {
        SignatureScheme::Ed25519 | SignatureScheme::MlDsa65 => Ok(()),
    }
}

/// Sign `message` with every scheme the key can provide.
///
/// A [`HybridKeypair`] produces one part per scheme in [`available_schemes`]
/// order: Ed25519 first, ML-DSA-65 second. A bare Ed25519 [`SigningKey`]
/// produces only the Ed25519 part, keeping the earlier Ed25519-only callers
/// working. Use [`HybridKeypair`] when the post-quantum part is required.
pub fn sign_hybrid<K: HybridSigner + ?Sized>(signing_key: &K, message: &[u8]) -> HybridSignature {
    HybridSignature::new(signing_key.sign_parts(message))
}

/// A set of verifying keys that can check one part of a hybrid signature.
///
/// Implemented for a bare Ed25519 [`VerifyingKey`] (classical-only: an
/// ML-DSA-65 part is refused as having no verifying key), for an ML-DSA-65
/// [`MlDsaVerifyingKey<MlDsa65>`] (post-quantum-only), and for
/// [`HybridPublicKey`] (requires both parts).
pub trait HybridVerifier {
    /// Whether a complete signature for this verifier must carry `scheme`.
    fn requires(&self, scheme: SignatureScheme) -> bool;

    /// Verify one declared part.
    fn verify_part(
        &self,
        scheme: SignatureScheme,
        message: &[u8],
        body: &[u8],
    ) -> SignatureResult<()>;
}

impl HybridVerifier for VerifyingKey {
    fn requires(&self, scheme: SignatureScheme) -> bool {
        scheme == SignatureScheme::Ed25519
    }

    fn verify_part(
        &self,
        scheme: SignatureScheme,
        message: &[u8],
        body: &[u8],
    ) -> SignatureResult<()> {
        match scheme {
            SignatureScheme::Ed25519 => verify_ed25519_part(self, message, body),
            SignatureScheme::MlDsa65 => Err(SignatureError::MissingVerifyingKey(scheme)),
        }
    }
}

impl HybridVerifier for MlDsaVerifyingKey<MlDsa65> {
    fn requires(&self, scheme: SignatureScheme) -> bool {
        scheme == SignatureScheme::MlDsa65
    }

    fn verify_part(
        &self,
        scheme: SignatureScheme,
        message: &[u8],
        body: &[u8],
    ) -> SignatureResult<()> {
        match scheme {
            SignatureScheme::Ed25519 => Err(SignatureError::MissingVerifyingKey(scheme)),
            SignatureScheme::MlDsa65 => verify_ml_dsa_part(self, message, body),
        }
    }
}

impl HybridVerifier for HybridPublicKey {
    fn requires(&self, scheme: SignatureScheme) -> bool {
        matches!(scheme, SignatureScheme::Ed25519 | SignatureScheme::MlDsa65)
    }

    fn verify_part(
        &self,
        scheme: SignatureScheme,
        message: &[u8],
        body: &[u8],
    ) -> SignatureResult<()> {
        match scheme {
            SignatureScheme::Ed25519 => verify_ed25519_part(&self.ed25519, message, body),
            SignatureScheme::MlDsa65 => verify_ml_dsa_part(&self.ml_dsa, message, body),
        }
    }
}

fn verify_ed25519_part(
    public_key: &VerifyingKey,
    message: &[u8],
    body: &[u8],
) -> SignatureResult<()> {
    let bytes: [u8; ED25519_SIGNATURE_BYTES] = body
        .try_into()
        .map_err(|_| SignatureError::MalformedPart(SignatureScheme::Ed25519))?;
    let signature = DalekSignature::from_bytes(&bytes);
    public_key
        .verify_strict(message, &signature)
        .map_err(|_| SignatureError::Invalid)
}

fn verify_ml_dsa_part(
    public_key: &MlDsaVerifyingKey<MlDsa65>,
    message: &[u8],
    body: &[u8],
) -> SignatureResult<()> {
    if body.len() != ML_DSA65_SIGNATURE_BYTES {
        return Err(SignatureError::MalformedPart(SignatureScheme::MlDsa65));
    }
    let encoded = EncodedSignature::<MlDsa65>::try_from(body)
        .map_err(|_| SignatureError::MalformedPart(SignatureScheme::MlDsa65))?;
    let signature = MlDsaSignature::<MlDsa65>::decode(&encoded)
        .ok_or(SignatureError::MalformedPart(SignatureScheme::MlDsa65))?;
    public_key
        .verify(message, &signature)
        .map_err(|_| SignatureError::Invalid)
}

/// Verify every part of a hybrid signature and require the parts the verifier
/// expects.
///
/// Rejects an empty part list, more parts than [`MAX_SIGNATURE_PARTS`], a
/// duplicate scheme, an empty part, an unknown scheme (through the scheme
/// availability check) and an unavailable scheme. Every declared part must
/// verify; a single bad part fails the whole signature. A declared part whose
/// scheme has no verifying key is [`SignatureError::MissingVerifyingKey`]; a
/// scheme the verifier requires but the signature omits is
/// [`SignatureError::MissingPart`].
///
/// Ed25519 is verified with `ed25519-dalek`'s `verify_strict` on the full
/// 64-byte body. ML-DSA-65 is verified with the RustCrypto `ml-dsa` crate on
/// the full 3309-byte body. Verification does not branch on secret key bytes.
pub fn verify_hybrid<V: HybridVerifier + ?Sized>(
    verifier: &V,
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

        verifier.verify_part(part.scheme, message, &part.bytes)?;
    }

    for &scheme in available_schemes() {
        if verifier.requires(scheme) && signature.part(scheme).is_none() {
            return Err(SignatureError::MissingPart(scheme));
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

    /// A declared part's scheme has no verifying key in the supplied key set.
    #[error("no verifying key for signature scheme: {0}")]
    MissingVerifyingKey(SignatureScheme),

    /// The verifier requires a scheme the signature does not carry.
    #[error("hybrid signature is missing required scheme: {0}")]
    MissingPart(SignatureScheme),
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
    use std::time::Instant;

    const SEED: [u8; 32] = [7u8; 32];

    fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&SEED)
    }

    fn hybrid_keypair() -> HybridKeypair {
        HybridKeypair::from_seed(&SEED)
    }

    fn hybrid_signed(message: &[u8]) -> HybridSignature {
        sign_hybrid(&hybrid_keypair(), message)
    }

    #[test]
    fn hybrid_sign_then_verify_both_parts_and_individually() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"ovvc hybrid signature test";
        let signature = sign_hybrid(&keypair, message);

        assert_eq!(signature.parts.len(), 2);
        assert_eq!(signature.parts[0].scheme, SignatureScheme::Ed25519);
        assert_eq!(signature.parts[1].scheme, SignatureScheme::MlDsa65);
        assert_eq!(signature.parts[0].bytes.len(), ED25519_SIGNATURE_BYTES);
        assert_eq!(signature.parts[1].bytes.len(), ML_DSA65_SIGNATURE_BYTES);

        verify_hybrid(&public, message, &signature).expect("both parts verify");

        let only_ed25519 = HybridSignature::new(vec![signature.parts[0].clone()]);
        verify_hybrid(&public.ed25519, message, &only_ed25519).expect("Ed25519 part verifies");

        let only_ml_dsa = HybridSignature::new(vec![signature.parts[1].clone()]);
        verify_hybrid(&public.ml_dsa, message, &only_ml_dsa).expect("ML-DSA-65 part verifies");

        // A verifier with both keys refuses a signature that carries one part.
        assert_eq!(
            verify_hybrid(&public, message, &only_ed25519),
            Err(SignatureError::MissingPart(SignatureScheme::MlDsa65))
        );
        assert_eq!(
            verify_hybrid(&public, message, &only_ml_dsa),
            Err(SignatureError::MissingPart(SignatureScheme::Ed25519))
        );
    }

    #[test]
    fn flipping_the_ed25519_part_fails() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"flip the classical part";
        let mut signature = sign_hybrid(&keypair, message);

        signature.parts[0].bytes[0] ^= 0x01;
        assert_eq!(
            verify_hybrid(&public, message, &signature),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn flipping_the_ml_dsa_part_fails() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"flip the post-quantum part";
        let mut signature = sign_hybrid(&keypair, message);

        signature.parts[1].bytes[0] ^= 0x01;
        assert_eq!(
            verify_hybrid(&public, message, &signature),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn flipping_the_message_fails() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"flip one message byte";
        let signature = sign_hybrid(&keypair, message);

        let mut flipped = message.to_vec();
        flipped[0] ^= 0x01;
        assert_eq!(
            verify_hybrid(&public, &flipped, &signature),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn a_signature_with_the_wrong_ml_dsa_key_is_refused() {
        let keypair = hybrid_keypair();
        let message = b"correct Ed25519, wrong ML-DSA-65";
        let signature = sign_hybrid(&keypair, message);

        let other = HybridKeypair::from_seed(&[9u8; 32]).public();
        let mixed = HybridPublicKey {
            ed25519: keypair.public().ed25519,
            ml_dsa: other.ml_dsa,
        };

        assert_eq!(
            verify_hybrid(&mixed, message, &signature),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn ed25519_only_signature_is_refused_when_both_keys_are_required() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"classical-only signature";
        let only_ed25519 = sign_hybrid(&keypair.ed25519, message);

        assert_eq!(only_ed25519.parts.len(), 1);
        assert_eq!(only_ed25519.parts[0].scheme, SignatureScheme::Ed25519);
        assert_eq!(
            verify_hybrid(&public, message, &only_ed25519),
            Err(SignatureError::MissingPart(SignatureScheme::MlDsa65))
        );

        // The same signature is still usable by a classical-only caller.
        verify_hybrid(&public.ed25519, message, &only_ed25519)
            .expect("Ed25519-only callers keep working");
    }

    #[test]
    fn a_classical_verifier_refuses_a_post_quantum_part_it_has_no_key_for() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = b"classical verifier, hybrid signature";
        let signature = sign_hybrid(&keypair, message);

        assert_eq!(
            verify_hybrid(&public.ed25519, message, &signature),
            Err(SignatureError::MissingVerifyingKey(
                SignatureScheme::MlDsa65
            ))
        );
    }

    #[test]
    fn both_schemes_are_available_in_ed25519_first_order() {
        assert_eq!(
            available_schemes(),
            &[SignatureScheme::Ed25519, SignatureScheme::MlDsa65]
        );
        assert_eq!(scheme_available(SignatureScheme::Ed25519), Ok(()));
        assert_eq!(scheme_available(SignatureScheme::MlDsa65), Ok(()));
    }

    #[test]
    fn canonical_envelope_round_trip_is_byte_identical() {
        let signature = hybrid_signed(b"canonical two-part envelope");
        let encoded = signature.encode().expect("encode");
        let decoded = HybridSignature::decode(&encoded).expect("decode");

        assert_eq!(decoded, signature);
        assert_eq!(decoded.encode().expect("re-encode"), encoded);
        assert_eq!(
            encoded.len(),
            2 + (1 + 2 + ED25519_SIGNATURE_BYTES) + (1 + 2 + ML_DSA65_SIGNATURE_BYTES)
        );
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
    fn a_hand_built_hybrid_decodes_and_a_missing_key_is_a_distinct_refusal() {
        let key = signing_key();
        let verifying = key.verifying_key();
        let message = b"hand-built hybrid";
        let ed25519 = sign_hybrid(&key, message);
        let hybrid = HybridSignature::new(vec![
            ed25519.parts[0].clone(),
            SignaturePart {
                scheme: SignatureScheme::MlDsa65,
                bytes: vec![0u8; ML_DSA65_SIGNATURE_BYTES],
            },
        ]);

        let encoded = hybrid.encode().expect("the envelope can carry two parts");
        let decoded = HybridSignature::decode(&encoded).expect("the envelope decodes");
        assert_eq!(decoded, hybrid);
        assert_eq!(
            verify_hybrid(&verifying, message, &decoded),
            Err(SignatureError::MissingVerifyingKey(
                SignatureScheme::MlDsa65
            ))
        );

        // A signature that requires both keys is refused differently when the
        // post-quantum part is only a zero-filled placeholder: it is not a
        // decodable ML-DSA-65 signature.
        let public = hybrid_keypair().public();
        assert_eq!(
            verify_hybrid(&public, message, &decoded),
            Err(SignatureError::MalformedPart(SignatureScheme::MlDsa65))
        );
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

    #[test]
    fn ml_dsa_65_sizes_are_pinned() {
        assert_eq!(ML_DSA65_PUBLIC_KEY_BYTES, 1952);
        assert_eq!(ML_DSA65_SIGNATURE_BYTES, 3309);

        let keypair = hybrid_keypair();
        let public = keypair.public();
        assert_eq!(public.ml_dsa.encode().len(), 1952);

        let signature = sign_hybrid(&keypair, b"sizes");
        assert_eq!(
            signature.part(SignatureScheme::MlDsa65).unwrap().len(),
            3309
        );
    }

    #[test]
    fn one_kib_message_sign_and_verify_cost() {
        let keypair = hybrid_keypair();
        let public = keypair.public();
        let message = vec![0x5a; 1024];
        const ITERATIONS: u32 = 10;

        let sign_start = Instant::now();
        let mut signature = None;
        for _ in 0..ITERATIONS {
            signature = Some(sign_hybrid(&keypair, &message));
        }
        let sign_elapsed = sign_start.elapsed();
        let signature = signature.expect("at least one signature");

        let verify_start = Instant::now();
        for _ in 0..ITERATIONS {
            verify_hybrid(&public, &message, &signature).expect("valid signature");
        }
        let verify_elapsed = verify_start.elapsed();

        let per_sign = sign_elapsed / ITERATIONS;
        let per_verify = verify_elapsed / ITERATIONS;
        println!(
            "1 KiB hybrid sign: {:?} per operation, verify: {:?} per operation \
             ({} iterations each, envelope {} bytes)",
            per_sign,
            per_verify,
            ITERATIONS,
            signature.encode().expect("encode").len()
        );

        assert_eq!(signature.parts.len(), 2);
    }
}
