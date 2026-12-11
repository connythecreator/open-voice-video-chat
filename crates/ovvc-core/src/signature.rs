//! Hybrid signature envelope for ovvc events.
//!
//! # Both backends are real and events use them
//!
//! This module produces and verifies Ed25519 and ML-DSA-65 (FIPS 204)
//! signatures. [`available_schemes`] returns `[Ed25519, MlDsa65]` and
//! [`HybridKeypair`] carries both signing keys. The envelope is unchanged from
//! the Ed25519-only pass: adding ML-DSA-65 did not move any earlier byte on the
//! wire.
//!
//! New event writes sign with the hybrid envelope. An event signature also
//! carries the author's ML-DSA-65 verifying key as a `ml-dsa-65-verifying-key`
//! part, because the `AuthorId` is only the Ed25519 key: a peer cannot derive
//! the post-quantum key from it. `SignedEvent::verify` checks that part and
//! binds it into the message both signature parts cover. See
//! `docs/superpowers/specs/2026-12-11-pq-signatures.md` for the remaining
//! limitation: until an identity version commits the ML-DSA-65 key to the
//! `AuthorId`, the key is bound by the classical signature rather than pinned.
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
    EncodedSignature, EncodedVerifyingKey, Keypair as _, MlDsa65, Seed as MlDsaSeed,
    Signature as MlDsaSignature, SignatureEncoding as _, Signer as _,
    SigningKey as MlDsaSigningKey, Verifier as _, VerifyingKey as MlDsaVerifyingKey,
};
use serde::{Deserialize, Serialize};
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

/// How new event writes are signed.
///
/// The default is [`EventSignaturePolicy::Hybrid`] and must stay the default:
/// it is the post-quantum authenticity claim. [`EventSignaturePolicy::Ed25519`]
/// is an explicit low-bandwidth choice that produces the 64-byte legacy shape
/// and gives up that claim. No caller may switch to it silently; the
/// configuration layer refuses it unless the low-bandwidth profile enabled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventSignaturePolicy {
    /// Ed25519 plus ML-DSA-65 plus the carried ML-DSA-65 verifying key
    /// (5336 bytes for the full envelope).
    #[default]
    Hybrid,
    /// Ed25519 only (64 bytes), the legacy event shape. Events written this way
    /// carry no post-quantum authentication.
    Ed25519,
}

impl EventSignaturePolicy {
    pub const ALL: [Self; 2] = [Self::Hybrid, Self::Ed25519];

    /// The configuration/wire name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Ed25519 => "ed25519",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|policy| policy.name() == name.trim().to_ascii_lowercase())
    }

    /// The line the daemon reports in its capability list.
    pub const fn report_name(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid-v1",
            Self::Ed25519 => "ed25519",
        }
    }

    /// Whether new events carry a post-quantum signature.
    pub const fn is_post_quantum(self) -> bool {
        matches!(self, Self::Hybrid)
    }

    /// The size of a signature this policy writes for an event body of no
    /// variable length.
    pub const fn signature_bytes(self) -> usize {
        match self {
            Self::Hybrid => {
                2 + (1 + 2 + ED25519_SIGNATURE_BYTES)
                    + (1 + 2 + ML_DSA65_SIGNATURE_BYTES)
                    + (1 + 2 + ML_DSA65_PUBLIC_KEY_BYTES)
            }
            Self::Ed25519 => ED25519_SIGNATURE_BYTES,
        }
    }
}

/// A signature scheme named by a hybrid signature part.
///
/// The numeric ids are part of the wire format and never change. A scheme can
/// be *declared* without being *available*; see [`scheme_available`]. This
/// build implements all three declared ids, but only `Ed25519` and `MlDsa65`
/// are signature schemes; `MlDsa65VerifyingKey` is the key-carrier part an
/// event signature uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureScheme {
    /// Ed25519, the classical signature used by event and identity today.
    Ed25519 = 1,
    /// ML-DSA-65 (FIPS 204), the post-quantum signature in the hybrid part.
    MlDsa65 = 2,
    /// The author's encoded ML-DSA-65 verifying key.
    ///
    /// This is not a signature. An event carries it as a third part so a
    /// verifier can check the ML-DSA-65 signature from the event alone; an
    /// `AuthorId` is only an Ed25519 key and does not reveal the post-quantum
    /// key. Id `3` is stable and must never be reused.
    MlDsa65VerifyingKey = 3,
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
            Self::MlDsa65VerifyingKey => "ml-dsa-65-verifying-key",
        }
    }

    /// Decode a stable wire id. `None` means the id is unknown to this version.
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Ed25519),
            2 => Some(Self::MlDsa65),
            3 => Some(Self::MlDsa65VerifyingKey),
            _ => None,
        }
    }

    /// Whether this scheme names a signature rather than a verifying key.
    pub const fn is_signature(self) -> bool {
        matches!(self, Self::Ed25519 | Self::MlDsa65)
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
                // `available_schemes` never contains the key-carrier scheme.
                SignatureScheme::MlDsa65VerifyingKey => {
                    unreachable!("the verifying-key scheme is not a signature scheme")
                }
            })
            .collect()
    }
}

/// Schemes this build can actually sign and verify.
///
/// Exactly `[Ed25519, MlDsa65]`. Ed25519 stays first so every Ed25519 byte of
/// the earlier envelope is unchanged. The key-carrier scheme is not here: it
/// is not a signature and `HybridKeypair` must not emit it. The returned slice
/// is stable for the life of the process and follows scheme-id order.
pub fn available_schemes() -> &'static [SignatureScheme] {
    const AVAILABLE: &[SignatureScheme] = &[SignatureScheme::Ed25519, SignatureScheme::MlDsa65];
    AVAILABLE
}

/// Refuse a scheme that is declared but not implemented in this build.
///
/// All three declared schemes are implemented, so this is `Ok` for all of
/// them. The key-carrier scheme is not a signature; a verifier refuses it as a
/// part, but encoding and event verification use it. This remains the single
/// place a future declared-but-unimplemented scheme would be refused; an
/// unknown id cannot be named by [`SignatureScheme`] and is rejected by the
/// envelope decoder as `unknown signature scheme id: <id>`.
pub fn scheme_available(scheme: SignatureScheme) -> SignatureResult<()> {
    match scheme {
        SignatureScheme::Ed25519
        | SignatureScheme::MlDsa65
        | SignatureScheme::MlDsa65VerifyingKey => Ok(()),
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
            SignatureScheme::MlDsa65 | SignatureScheme::MlDsa65VerifyingKey => {
                Err(SignatureError::MissingVerifyingKey(scheme))
            }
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
            SignatureScheme::Ed25519 | SignatureScheme::MlDsa65VerifyingKey => {
                Err(SignatureError::MissingVerifyingKey(scheme))
            }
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
            SignatureScheme::MlDsa65VerifyingKey => {
                Err(SignatureError::MissingVerifyingKey(scheme))
            }
        }
    }
}

impl HybridPublicKey {
    /// The canonical 1952-byte encoding of this key's ML-DSA-65 verifying key.
    ///
    /// Event signatures carry these bytes so a verifier can check the
    /// post-quantum part without a separate key exchange.
    pub fn ml_dsa_bytes(&self) -> Vec<u8> {
        self.ml_dsa.encode().to_vec()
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

/// Verify an ML-DSA-65 signature against an encoded verifying key.
///
/// Used by the event log: an event signature carries its author's encoded
/// ML-DSA-65 verifying key, so verification does not need a separate key
/// exchange. The key must be exactly [`ML_DSA65_PUBLIC_KEY_BYTES`] bytes and
/// decode as a valid FIPS 204 public key; a malformed key is
/// [`SignatureError::MalformedPart`] for the key-carrier scheme, never a
/// successful verification against a dummy key.
pub fn verify_ml_dsa65_encoded(
    encoded_key: &[u8],
    message: &[u8],
    body: &[u8],
) -> SignatureResult<()> {
    if encoded_key.len() != ML_DSA65_PUBLIC_KEY_BYTES {
        return Err(SignatureError::MalformedPart(
            SignatureScheme::MlDsa65VerifyingKey,
        ));
    }
    let encoded = EncodedVerifyingKey::<MlDsa65>::try_from(encoded_key)
        .map_err(|_| SignatureError::MalformedPart(SignatureScheme::MlDsa65VerifyingKey))?;
    let public_key = MlDsaVerifyingKey::<MlDsa65>::decode(&encoded);
    verify_ml_dsa_part(&public_key, message, body)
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
    fn the_key_carrier_scheme_is_encoded_and_verifiable() {
        assert_eq!(
            SignatureScheme::from_id(3),
            Some(SignatureScheme::MlDsa65VerifyingKey)
        );
        assert_eq!(
            SignatureScheme::MlDsa65VerifyingKey.as_str(),
            "ml-dsa-65-verifying-key"
        );
        assert!(!SignatureScheme::MlDsa65VerifyingKey.is_signature());

        let keypair = hybrid_keypair();
        let public = keypair.public();
        let encoded_key = public.ml_dsa_bytes();
        assert_eq!(encoded_key.len(), ML_DSA65_PUBLIC_KEY_BYTES);

        let message = b"an event carries this key";
        let signature = keypair.ml_dsa.sign(message);
        verify_ml_dsa65_encoded(&encoded_key, message, signature.to_bytes().as_slice())
            .expect("the carried key verifies its own signature");
        assert_eq!(
            verify_ml_dsa65_encoded(
                &encoded_key,
                b"another message",
                signature.to_bytes().as_slice()
            ),
            Err(SignatureError::Invalid)
        );
        // A truncated key is refused as a malformed key part, not a bad signature.
        let short = &encoded_key[..ML_DSA65_PUBLIC_KEY_BYTES - 1];
        assert_eq!(
            verify_ml_dsa65_encoded(short, message, signature.to_bytes().as_slice()),
            Err(SignatureError::MalformedPart(
                SignatureScheme::MlDsa65VerifyingKey
            ))
        );
    }

    #[test]
    fn event_signature_policies_name_their_wire_cost() {
        assert_eq!(
            EventSignaturePolicy::default(),
            EventSignaturePolicy::Hybrid
        );
        assert_eq!(EventSignaturePolicy::Hybrid.name(), "hybrid");
        assert_eq!(EventSignaturePolicy::Ed25519.name(), "ed25519");
        assert_eq!(
            EventSignaturePolicy::from_name("ed25519"),
            Some(EventSignaturePolicy::Ed25519)
        );
        assert_eq!(
            EventSignaturePolicy::Hybrid.signature_bytes(),
            2 + 3
                + ED25519_SIGNATURE_BYTES
                + 3
                + ML_DSA65_SIGNATURE_BYTES
                + 3
                + ML_DSA65_PUBLIC_KEY_BYTES
        );
        assert_eq!(
            EventSignaturePolicy::Hybrid.signature_bytes(),
            ML_DSA65_PUBLIC_KEY_BYTES + ML_DSA65_SIGNATURE_BYTES + ED25519_SIGNATURE_BYTES + 11
        );
        assert_eq!(
            EventSignaturePolicy::Ed25519.signature_bytes(),
            ED25519_SIGNATURE_BYTES
        );
        assert!(EventSignaturePolicy::Hybrid.is_post_quantum());
        assert!(!EventSignaturePolicy::Ed25519.is_post_quantum());
        assert_eq!(EventSignaturePolicy::Hybrid.report_name(), "hybrid-v1");
        assert_eq!(EventSignaturePolicy::Ed25519.report_name(), "ed25519");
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

    /// Cross-check against the ML-DSA-65 example vector shipped in the
    /// `ml-dsa` crate's own `tests/examples` directory, plus a deterministic
    /// signature over a fixed message.
    ///
    /// The seed is bytes `0x00..=0x1f`. The encoded verifying key is pinned to
    /// the example public key, so a dependency change that moves key generation
    /// is visible even though the crate's packaged ACVP JSON is not part of the
    /// registry archive. The signature is the deterministic FIPS 204 variant
    /// (`rnd = 0`, which is what the crate's `Signer` impl uses for a
    /// `SigningKey`), so pinning it makes a change to signing or encoding
    /// visible too.
    ///
    /// This is **not** an independent FIPS 204 ACVP known-answer test: the NIST
    /// ACVP `keyGen`/`sigGen` JSON files are not packaged with the crate. It is
    /// an external key-generation cross-check plus a deterministic regression
    /// vector, and the pinned sizes above cover the rest.
    #[test]
    fn ml_dsa_65_keygen_and_signature_vectors_are_pinned() {
        let seed: [u8; 32] = core::array::from_fn(|i| i as u8);
        let seed: MlDsaSeed = seed.into();
        let key = <MlDsaSigningKey<MlDsa65>>::from_seed(&seed);

        let encoded = key.verifying_key().encode();
        assert_eq!(encoded.len(), ML_DSA65_PUBLIC_KEY_BYTES);
        assert_eq!(
            hex::encode(encoded.as_slice()),
            "48683d91978e31eb3dddb8b0473482d2b88a5f625949fd8f58a561e696bd4c27d05b38dbb2edf01e664efd81be1ea893688ce68aa2d51c5958f8bbc6eb4e89ee67d2c0320954d57212cac7229ff1d6eaf03928bd51511f8d88d847736c7de2730d5978e5410713160978867711bf5539a0bfc4c350c2be572baf0ee2e2fb16ccfea08028d99ac49aebb75937ddce111cdab62fff3cea8ba2233d1e56fbc5c5a1e726de63fadd2af016b119177fa3d971a2d9277173fce55b67745af0b7c21d597dbeb93e6a32f341c49a5a8be9e825088d1f2aa45155d6c8ae15367e4eb003b8fdf7851071949739f9fff09023eaf45104d2a84a45906eed4671a44dc28d27987bb55df69e9e8561f61a80a72699503865fed9b7ee72a8e17a19c408144f4b29afef7031c3a6d8571610b42c9f421245a88f197e16812b031159b65b9687e5b3e934c5225ae98a79ba73d2b399d73510effad19e53b8450f0ba8fce1012fd98d260a74aaaa13fae249a006b1c34f5ba0b882f26378222fb36f2283c243f0ffeb5f1bb414a0a70d55e3d40a56b6cbc88ae1f03b7b2882d98deea28e145c9dedfd8eaf1cef2ed94a8b050f8964f46d1ea0d0c2a43e0dda6182adbf4f6ed175b6742257859bf22f3a417ecf1f9d89317b5e539d587af16b9e1313e04514ffa64ba8b3ff2b8321f8811cb3fb022c8f644e70a4b80a2fbfee604abb7379091ea8e6c5c74dfc0283666b40c0793870028204a136bf5da9568eb798d349038bdb0c11e03445e7847cb5069c75cf28ac601c7799d958210ddbcb226e51afef9f1de47b073873d6d3f97456bede085082e74a298b2cd48f4b3093155f366c8fa601c6af858dfa32c08491b2a29887f90335949a5d6edaa679882a3a95d6bf6d970a221f4b9d3d8cbf384af81aac95e2b3294e04789ac83727a5dc04559f96af41d8a053516feeeebc52746eb6ab2819e09108710d835f011fa63065872ad334d5cdffb2b2310507e92fc993ae317da97f4f309cdaf0f67ed99d90215576083849f953b246d7fedb3fdb67679850a5ad404e64147fb7cf4f6aeddd05afb4b834968d1fe88014960dce5d942236526e12a478d69e5fbe6970310b308c06845018cfc7b2ab430a13a6b1ac7bb02cccbb3d911ac2f11068613fbe029bfdce02cf5cd38950ed72c83944edfbc75615af87f864c051f3c55456c5412863a40c06d1dab562bdff0571b8d3c3917bbd300880bba5e998239b95fa91b7d6416d4f398b3adbcd30983ed3592b4d9ef7d4236fd00f50d98aa53a235ac4172720f77d96172672980cfe8ff7a5a702783edc2ba31b2259015a112fc7f468a9c2f9464039002d30ef678b4cb798bc116216bf7a9a7c18ba03b7b58fd07515d3115049d3614be7a07e744300750df1d2c58753389059eafc3d785ccdd31c07648bedc03a5c3b8ad46d064d59c13d57374729fc4e295362e2a5191204530428bc1522afa28ff5fe1655e304ca5bc8c27ad0e0c6a39dd4df28956c14b38cc93682cefe402bbd5e82d29c464e44eb5d37b48fc568dfe0cc6e8e16baea05e5135590f19294e73e8367b0216dbb815030b9de55913f08039c42351c59e5515dd5af8e089a15e625e8f6dee639386c46497d7a263288774de581a7de9629b41b4424141f978fb8331208efdec3c6e0de39bc57063f3dcd6c470373c08891ea29cbc7cc6d6483b8889083ace86aa7b51b1c2cfe6e2ad18d97ce36fbc56ea42fae97e6a7ac114864478c366df1ebb1e7b11a9098504fd5975bdf1f49dc70002b63c1739a9d263fbad4073f6a9f6c2b8af4b4c332a103a0cffa5deeb2d062ca3c215fd360026be7c5164f4a4424ef74948804d66f46487732c8202c795478647b4ea71d627c086024cca354a41f0877b38f19b3774ad2095c8da53b069e21c76ae2d2007e16719ed40080d334f7da52e9f5a5990439caf083a95b833f02ad10a08c1a6d0f260c007285bd4a2f47703a5aef465287d253b18ac22514316210ff566814b10f87a293d6f199d3c3959990d0c1268b4f50d5f9fcefbbf237bd0c28b80182d6659741f14f10bfbb21bba12ab620aa2396f56c0686b4ea9017990224216b2fe8ad76c4a9148eef9a86a3635a6aa77bc1dcfb6fba59a77dfda9b7530dc0ca8648c8d973738e01bab8f08b4905e84aa4641bd602410cd97520265f2f231f2b35e15eb2fa04d2bd94d5a77abaf1e0e161010a990087f5b46ea988b2bc0512fda0fa923dadd6c45c5301d09483673265b5ab2e10f4ba520f6bbad564a5c3d5e27bdb080f7d20e13296a3181954c39c649c943ebe17df5c1f7aae0a8fe126c477585a5d4d648a0d008b6af5e8cd31be69a9296d4f3fd25ed86f221e4b93f65f5929967533624b9235750c30707550b58536d109a7131c5a5bbe4a5715567c12534aec7660761eebb9fae2891c774589b80e566ad557ddef7367196b7227ea9870ef09ddfec79d6b9319a6879b5205d76bf7aba5acf33afb59d17fc54e68383d6be5a08e9b66da53dcde008bb294b8582bd132cdcc49959fdbc21e52721880c8ad0352c79f03a43bbd84c4cdfdc6c529005e1e7cd9a349a7168a35569ba5dea818968d5a91466bd6e64e20bf62417198afc4e81c28dd77ed4028232398b52fbde86bc84f475b9016710ce2aabc11a06b4dbac901ec16cf365ca3f2d53813948a693a0f93e79c46ca5d5a6dca3d28ca50ad18bd13fca55059dd9b185f79f9c47196a4e81b2104bc460a051e02f2e8444f"
        );

        let message = b"ovvc ml-dsa-65 known-answer test";
        let signature = key.sign(message);
        let encoded_signature = signature.to_bytes();
        assert_eq!(encoded_signature.len(), ML_DSA65_SIGNATURE_BYTES);
        assert_eq!(
            hex::encode(encoded_signature.as_slice()),
            "0b5a4c76d882ef09ce88cc3501439d79688be7a529000965af8db3156228ef69a945554698dd1dba21afb18640f0c5072a766a739c0a94f6d21b922c5066cd8036cf77bea511dc5e0675de610f0aad0557ad6b7e6c76e54efbb9c4514a384c60400acd9109a912ff72f4c627c39dfb44e66917fb01466ce267fc1b640b30ead6b542ff893e5e83b41de60dfc07514583316154a3ec301381a368ca4c4c1ca5a88a07086cef6bb2cd91830273013dd00c1d76c31a72cb2a39f5aa53c892dd4e53b9c4ff859b559709ea901261fc7aa37a38f66764af95361d5c03fac38b39a440e6845a49ff36f9d3dd8fc07f07a6244d77b379158523341aa3fb11609f4573aa73c558c5eb85f0e5de52c4fd002c9ea41a449d6975a8d6f3702e345825485f4a51c60097a56529e685241670e08f0fae83af61388d3871825bc33c163434401cd5bc1b9e6764801c9e9d1871e3d023c49045306616f1352bc14fafabc657ca1fea0cdcf4f95e95def882e1b2c5cf51bfdae65b8563246218a99b9813fe792335d29139b9062ddd0092bda57376f0c9fcf69bc1ab8bc79df7bf8f9d510c6891697984cfcf76c4339c727de7b9196a4cf7c1946ebd0a5d51a691c9619397bf452753c8a534eb171b572b1600cf4ed7548043905812d50af6aa3701c7395d4da348de8703e109cdd12546bb62625ec6851aee9039c8990651d34abfc3f0fc6ba7e22871816bf50c11859e8a420a1caba257b73e568d03939fd34285313580757ea805122fc61e0560b1327a77b1194a7462ca7f09ad776d501792bfcae71655362d6f84ab6ba2d9d56ee5e3aa363b9c28c8aa7ca946e6e9c4701bf9cc0b9809ba886593ef672787d9d7caa6c2edf60f927d317fa4006b95cf5201fe1eb40a6970a5616ce3a1c1604df68816db66410dbc0ecd0ef773387ebe686774a526cda2344cb45e761fba9236e3a500bb1de00e0dd5c79be89def6ddca1e207297d3dcf7165a81e8fc39b91b2eb2c5cfef2c6c5b6b3863aee138f39748147795740db43b860725eb373268332e904946d7018ee199e9c4f4ec56aa582d54ab0f64e28d48607ee8c9caf2b1cfac4942830fabc5f5cc7783e0959b6e3362881df4cb56a49205a1de75d1738c6197af38277786e230fec487140993fc07c14b5e67e64524c9c04d62ad110d20a763126a2261f84ccb9d0dec56473ed96265cee65307559df19bf7515cef189dc2d5e3e411b79897bfac698a3fd84b9f4ce8111e0d943a9023d46df0c20bc22869789428beaf04cb4f98d11ebd2c8080f4ed1846cbd8ae09b42c45a7e0f30c2ffb9e80e2d2442a31a0507fdc5d94773b47b47ce1e686a2956f2f5164f4f00a250794a334f2bece8b13dfba2e5852ad556f97eaef6c1e3971d8fae1c47b30331018d88ca54fdb23e49cd1e34df0f5c51e0bcd778b1bdd47c970470265c2fdd0b5f72a77fed0b732077ab0bb040ae5a8cc2a8c77c0f8089fd8279950e5e1059fc6cb9b8311c3c4cf9ca98bb07903fe28c4787584e25fac82f8eca52f6aa09cae9f268c0d3a3c7bd7bed8110cac12489cf97eeef92b350613defef746abd533c3c554eb915624afc06d2a0d240df624910602864707a90a303e89764e10e15a3029e49eb8146cd8e45e811607e13ac9827550dc278f110c5620e60143f954a9a15542a10e5683ab57fba6f905d147eddfd3882a577322062f84a41d1a3f664968b7caaf0c1e6f6e6d202df8cdaf1142fa89add3be6a9203b7230e21db2b9fd6cac66bde3f55a4348f277c094dbdc45b1ab97cb6068ef577c23016574bf46de77fe106b2a49e76d4208ba1e32a781ec15c51f7b4869ee95c527a0b527085e51ed21d5d7673f21b33c09cade89f4ceb9bdf46e42c978cfae27ca829a7e8a052ae758363930b10abfc01197f29a58d8b68260a821a42898932659fbde80c021ab6d76b6d81b9cd0db1d0a89ddbfa253bf68ef673290c9714d2a206116a6e02aebf7eabbba43bc9d3ccc85f079df83c8759393cce5ae738952dfbbc781ee407ac2d7ac0166251fc4191d2317293018be1bda88dbdcdcf9fce12a91e73f94f2663c3c5df8cd5c0168cc1d38d4735d3df1cb6efbcf458b7d79cfacc2d77e8b825172232f959f29718b525de15f01ef29c6795fad21818175a9b9778014516f4d495744d30e26d0fe91424b59852aa9e3f6563080c6a9356d6f23d73fa38948dc3906acdc31eec24f20bd71fa7c6998771f82142dd100d445592d7a39d09e331af028867c06431673f1bc0171827c0e403992e9a92380ed64cf8657cd470d686ff6c0f0d1c4f0d640776ade5d856279c878be2cfa6ac5032c1c7bd83d65e7d10588a13eaadf37785628327c7f431afc7a2463851f1e802cdf6414de3ac71c04170a47bd9a2bf6045c14417b688e1b6650607f642ccf6c223737d444eb2f8c17f919b8137f3e580058a474472ec8252221d365969015fbc0e8fc4c78be134b945c0cb8964456dc3f63c045724ce55495004ec4f861265a283e1dcb206fe5d63083add3cadeab7fb592619bfd828737467e5c515791fdc9c2716c48882a8056626b59e1343c41682d72077b207d2aa9cd1bf96b61812aa6b45a23c0311cdf9d626e533e53d8a195c3a3e9907b68ee3738b270a44331f8196aee6c1ed33120026b98bcc0b1510d27deab5a22794e7bc22eb44f1e55e3703643f91b2a2b8d345a954429233c16423e2de3481180e0a6c5f41ec2c43ce1b7d536c042e6ef7c236a58e0da0e0f94421b83f0d5a88cd7857c4274ffd8a0d05c97e944018c94673e7d7f743b6b9293ecf16b71e5eb567bce63633af412aee0a9d7bed3c2b463391b74d68bea275be838265f54bc9d97164eb42b9e9acb8fc7e2c82816547a43b0eb31fdad7a6a506dbb0063df8a31e5e54d4c4c53a3ed23f80c1851ae748b092bd26b10cdc9275a80e654aa6b3f39cf28da1ff728824ccb2d941c234a9074237ce086cd8ec4e6803c79db522a8821ab48725f145cbd278662b617437478659617325c2df686380abba8077ba505c84c5aebce4b7183b3d57d66cde68a9b2762af96cc7ebfdfaaa7cae9ef95f9fac72d6b15f0885a36ee90fb53629ef75f710ca3669bed9900b66b50d01f0bd29ffb5973da9ce704b0ac5686f00258adbf0ed083c2a490eedd141d6745eee12b01a2f1f9c416fc9f63b3c189540abee265dc44c4285302fb9357f208cc747efec87fbc1638c7472a64800334477ea709a890c2b024f50dda0b4bf1d587eb2eeabf65fb9ff95739cdd844442e85d7c1f7c7c2750ecf108d0d38684244a7eeba4eb7027974e5015046c5b9d9056db8020ca947624a0eb015249599219964afffb4a286b217ba16a4c4e60e9662ed720c552f76cfd25c6752287c166e012fab1a1d9cab967b86c7dd6843430d6e471602039710c7e3b377bc80ebabb6010fba0063c383e8d16821f7159136baf3ea865ee29f183c0b15cda69777dd0313ef835c9e37691167e522dc90c87600668ecf4e56fcbbdb3cc84fdf94cd7a918392b3ba4eb9f7d643633ce534d5623c7a5cd66075525134f712f64075e8092a32ceff4df05fd1d4c6fb8254dd3b8b3177bda94c4b940f7e567562511adf444d88941071989d6ef24eda8f47e8209a74d10bad784b8fb3f742197906e818e8d50f38ad042defd59553d536d70869a176c75a770bc3470d9b58d9f664abd8b2434a5cb43c11b13134474c2d0cc287b8665b35a2f7de4e2e17d604d45ec84a96c8e22815792a7bccfc610882b88494337869d7bfc75719c9d780e6805ee58f87bbebd38e7c76983ef4befa6f4897511eec6d8604b6ef7afb0c9dd6fb797221772e83dea6748a681d1d046529471fc44d3dd33073bb3125007cb2ed9010c69ee378c548f3764aae8bcf4582a34f366d0d1370254b96e38e3c4f9bac5591efb9882e7581777450219abe16fa1df5e31fa877dafe7dd686a7d394a60559dba937dc59e17a5999bf2558863778520d019aa5b037dd86f2f8f331a64cfb6624d124a5a2b49456051691733bef6ff2815a5c2786d5b675115161966bdb90727bdac1c79113747fb4879d271494c639b3612d5e030abc9477c6782d20522cc07aa32ba4467f899e50ab750ef9caeb99ff4c78adb3bdb1957dc51b6ad351e57e16be175c0e0d9ba9f4cad796dda768061bebe799940002f535b159d13fc31837e678bd8ab718b1ab4d40fc197130712efa305fc45feb47e89cf54e204213dcc1dec4cded3c88ef331f1b15fea40cf9a84efc73520c99f3c4519391c3c619322f2e2c71719709463d615069f6d7752c8322d5e17c884dcc7a898e16618aef379daa5b02876d5345fee1ebd7a004bd5baf036d141f0ed8cc311beeac882ac4e2d6c716960e0b7b49275943a8146c8f3fbfd3edaa190d3a379fecc2c58fe58214d302d67769180d279ec99c612b3cf94a0d44e44fe3331569c93e19eb67deadf34487ff1e1430be60b83f232f9366b211e99214274021917e01a4a5a38b098029d1375f361d8de11550d76dd1eea2152b72590501161358615288605a9db66e74ee70112342d086f8287c2d3b59c5f07ed1ec021d3f44457678bff2557d83909eaac4d61e2e4e758ede08304097afe800214569b6d600000000000000000000000000000000000000000911171d1d23"
        );
        assert!(key.verifying_key().verify(message, &signature).is_ok());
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
