# Hybrid post-quantum signature envelope

Date: 2026-12-11
Status: envelope and both backends (Ed25519 and ML-DSA-65) implemented on
`pq-ml-dsa`. Event wiring is **pending**: events, identity and control frames
are still Ed25519-only, so no event-level post-quantum signature protection is
claimed.

## Intent

Event signatures are Ed25519 only. A passive attacker can record an event
today and, with a future quantum computer, forge a signature under an
`AuthorId` that is just an Ed25519 public key. That is the "harvest now, forge
later" signature risk.

The media KEM was already upgraded to X-Wing (X25519 + ML-KEM-768, merged
`03b3e25`). Signatures were the remaining classical-only part of the protocol.
The RustCrypto `ml-dsa` crate is now available here and pinned at `0.1.3`; a
probe generated `MlDsa65` keys, signed and verified, and reported the expected
`pk=1952`, `sig=3309` sizes. This pass adds the real ML-DSA-65 backend behind
the envelope fixed in the earlier pass, so no wire change was needed.

The backend is not event wiring. `ovvc-core` still signs events, identity and
control frames with Ed25519 only, so the harvest-now, forge-later risk for
event signatures is **not** closed by this pass.

## Non-goals

- A hand-written ML-DSA implementation.
- Vendoring an unaudited ML-DSA crate into this repository.
- Emitting a zero-length, all-zero or dummy part as a "post-quantum
  signature". Such a part is rejected as empty or as an invalid signature.
- Changing `ovvc-core` identity, event signing, invites or control frames.
  The event log still uses its fixed 64-byte Ed25519 signature and its current
  `EVENT_VERSION`.
- Changing the media KEM, the media packet format or any transport.
- A per-event ratchet, a group signature, or post-quantum transport
  authentication.

## Envelope

The envelope is versioned and length-delimited. All integers are big-endian.

```text
envelope := version:u8 | part-count:u8 | part[part-count]
part     := scheme-id:u8 | body-length:u16 | body:[u8; body-length]
```

Concretely:

| Field | Bytes | Meaning |
| --- | --- | --- |
| `version` | 1 | Envelope version, currently `1`. |
| `part-count` | 1 | Number of parts, `1..=8`. Zero is rejected. |
| `scheme-id` | 1 | Scheme identifier, see the table below. |
| `body-length` | 2 | Length of the following body, big-endian `u16`. Zero is rejected. |
| `body` | `body-length` | Scheme-specific detached signature. |

An Ed25519-only signature is therefore a 69-byte envelope:

```text
01        version 1
01        one part
01        scheme id 1 (Ed25519)
00 40     body length 64
<64 bytes of Ed25519 signature>
```

The decoder does not infer a body size from the scheme. The length field makes
the encoding self-describing and lets a second part be appended without moving
any Ed25519 byte. Ordering is the order the signer built the parts; the
canonical encoder emits them in `available_schemes()` order.

### Scheme ids

| Id | Name | `as_str()` | State | Body bytes |
| --- | --- | --- | --- | --- |
| `1` | Ed25519 | `ed25519` | available | 64 |
| `2` | ML-DSA-65 (FIPS 204) | `ml-dsa-65` | available | 3309 |

The ids are stable and must never be reused. `SignatureScheme::from_id` maps
only these two ids; any other id is an unknown scheme.

### Limits

| Constant | Value | Purpose |
| --- | --- | --- |
| `SIGNATURE_ENVELOPE_VERSION` | 1 | Envelope version byte. |
| `MAX_SIGNATURE_PARTS` | 8 | Bounds the declared part count. |
| `MAX_HYBRID_SIGNATURE_BYTES` | 16384 | Bounds a decoded envelope. |
| `ED25519_SIGNATURE_BYTES` | 64 | Ed25519 body length. |

A part body is limited to `u16::MAX` by the length field. An envelope over
16 KiB is refused before any per-part work.

## API and behaviour

Exported from `ovvc_crypto`:

```rust
pub enum SignatureScheme { Ed25519 = 1, MlDsa65 = 2 }
pub struct SignaturePart { pub scheme: SignatureScheme, pub bytes: Vec<u8> }
pub struct HybridSignature { pub parts: Vec<SignaturePart> }

pub struct HybridKeypair {
    pub ed25519: SigningKey,
    pub ml_dsa: ml_dsa::SigningKey<MlDsa65>,
}
pub struct HybridPublicKey {
    pub ed25519: VerifyingKey,
    pub ml_dsa: ml_dsa::VerifyingKey<MlDsa65>,
}

pub trait HybridSigner { /* fn sign_parts(...) */ }
pub trait HybridVerifier { /* fn requires(...), fn verify_part(...) */ }

pub fn available_schemes() -> &'static [SignatureScheme]; // [Ed25519, MlDsa65]
pub fn scheme_available(scheme: SignatureScheme) -> SignatureResult<()>;
pub fn sign_hybrid<K: HybridSigner + ?Sized>(key: &K, message: &[u8]) -> HybridSignature;
pub fn verify_hybrid<V: HybridVerifier + ?Sized>(
    keys: &V,
    message: &[u8],
    signature: &HybridSignature,
) -> SignatureResult<()>;
```

- `SignatureScheme::as_str()` returns `ed25519` or `ml-dsa-65`. `from_id` is a
  stable inverse for the two declared ids.
- `available_schemes()` returns exactly `[Ed25519, MlDsa65]`, Ed25519 first so
  every earlier Ed25519 wire byte is unchanged.
- `scheme_available` is `Ok` for both declared schemes.
- `HybridKeypair::generate()` fills one 32-byte seed from the system RNG.
  `from_seed(&[u8; 32])` derives both halves deterministically: Ed25519 uses
  the seed directly and the ML-DSA-65 seed is BLAKE3 domain-separated from the
  same input. `public()` returns both verifying keys.
- `sign_hybrid` produces one part per scheme the key can provide, in
  `available_schemes()` order. A `HybridKeypair` emits `[Ed25519, MlDsa65]`. A
  bare Ed25519 `SigningKey` still emits only the Ed25519 part, so the earlier
  classical-only API keeps working.
- `verify_hybrid` verifies **every** declared part. A `HybridPublicKey`
  requires both parts: a missing ML-DSA-65 part is `hybrid signature is
  missing required scheme: ml-dsa-65`. A bare Ed25519 `VerifyingKey` refuses an
  ML-DSA-65 part with `no verifying key for signature scheme: ml-dsa-65`; a
  bare ML-DSA-65 verifying key does the inverse. Every part is still verified
  independently and a single failure fails the whole signature.
- Ed25519 verification uses `ed25519-dalek` 2.2's `verify_strict` on the full
  64-byte body. ML-DSA-65 verification uses the RustCrypto `ml-dsa` crate on
  the full 3309-byte body. The crate does not implement or reimplement either
  primitive, and neither verification branches on secret key bytes.

### Refusal rules

| Input | Result |
| --- | --- |
| Envelope version other than `1` | `unsupported hybrid signature version: <n>` |
| Part count `0` | `hybrid signature has no parts` |
| Part count over `MAX_SIGNATURE_PARTS` | `hybrid signature envelope is too large` |
| Unknown scheme id, e.g. `99` | `unknown signature scheme id: 99` |
| Same scheme twice | `duplicate signature scheme: ed25519` |
| Zero-length body | `signature part is empty: ed25519` |
| Input shorter than the declared fields | `hybrid signature envelope is truncated` |
| Bytes after the last part | `hybrid signature envelope has trailing bytes` |
| Envelope over 16 KiB | `hybrid signature envelope is too large` |
| Body over `u16::MAX` on encode | `signature part is too large: <scheme>` |
| Wrong Ed25519 body length | `signature part has the wrong length: ed25519` |
| Wrong ML-DSA-65 body length or undecodable body | `signature part has the wrong length: ml-dsa-65` |
| Ed25519 or ML-DSA-65 verification failure | `signature verification failed` |
| Part whose scheme has no key in the verifier | `no verifying key for signature scheme: <scheme>` |
| Verifier requires a scheme the signature omits | `hybrid signature is missing required scheme: <scheme>` |
| Declared but unavailable scheme (future) | `signature scheme unavailable: <scheme>` |

The encoder applies the same duplicate, empty and size checks as the decoder,
so a signature that cannot be decoded is also not produced. Construction of
`HybridSignature::new` remains infallible; verification is the trust gate.

## Dependency

| Crate | Version | Features | Notes |
| --- | --- | --- | --- |
| `ml-dsa` | `=0.1.3` | `alloc`, `getrandom`, `zeroize` | RustCrypto ML-DSA (FIPS 204). Default features are off, so `pkcs8` is not compiled. The crate has not been independently audited; the exact pin is deliberate. |

The dev and test profiles optimise `ml-dsa`, `module-lattice` and `shake` at
`opt-level = 3`, matching the existing treatment of `ed25519-dalek` and
`sha2`, because the default debug speed makes a sign/verify budget meaningless.

## What this pass proves

- A generated `HybridKeypair` signs and verifies both parts together, and each
  part verifies individually through the matching verifying key.
- Flipping the Ed25519 part, flipping the ML-DSA-65 part, and flipping the
  message each fail with `signature verification failed`.
- A signature verified with the correct Ed25519 key but a different ML-DSA-65
  key is refused.
- An Ed25519-only signature is refused with `hybrid signature is missing
  required scheme: ml-dsa-65` when the verifier requires both parts.
- A bare Ed25519 verifier refuses an ML-DSA-65 part with `no verifying key for
  signature scheme: ml-dsa-65`.
- A two-part canonical envelope round-trips byte-for-byte.
- Empty part lists, duplicate schemes, unknown scheme ids, truncated input,
  trailing bytes and over-long input are each rejected with a distinct,
  stable error.
- ML-DSA-65 sizes are asserted: 1952-byte verifying key, 3309-byte signature.
  A dependency change that moves either size fails the test.
- A 1 KiB message signs and verifies. In the dev/test profile with the optimised
  crate tree the measured cost is about **9–10 ms per sign and 0.9–1.0 ms per
  verify**, with a 3381-byte two-part envelope. Measure the release binary
  before committing to an event-rate budget.

These are behavioural tests, not FIPS 204 known-answer vectors. KAT vectors
and an independent implementation cross-check remain requirements before the
scheme is enabled on events.

## Backend implemented, event wiring pending

**No event-level post-quantum signature exists in this build.** The backend is
real, but `ovvc-core` is untouched, so:

- Event, invite, identity and control-frame signatures remain Ed25519 only.
- The harvest-now, forge-later risk for signatures is **not** closed.
- Media key agreement is hybrid post-quantum already; media confidentiality is
  protected, but the signed control frames that authorise a media key are
  still Ed25519.
- `AuthorId`, the identity file, the event signature and every verifier stay as
  they are in this lane.

The event-wiring lane must:

1. **Carry both verifying keys.** Extend the identity file with the 1952-byte
   ML-DSA-65 verifying key and bump the identity version. Keep `AuthorId` as
   the Ed25519 key for compatibility, or introduce a new identity version that
   binds both keys; do not silently change the `AuthorId` derivation.
2. **Carry the signature.** Replace or extend the fixed 64-byte event signature
   with the `HybridSignature` envelope (or equivalent two-part fields), bump
   `EVENT_VERSION`, and carry both parts through postcard and every verifier.
3. **State the policy.** Decide whether every new event requires both parts or
   whether a dual-read window accepts Ed25519-only from older peers, and encode
   that decision at the event/identity version boundary. The envelope supports
   both; it does not choose.
4. **Keep the envelope version at `1`.** Adding a part did not change the
   layout because bodies are length-delimited and scheme-tagged. Bump it only
   for an incompatible envelope change.
5. **Add FIPS 204 known-answer vectors** and an independent implementation
   cross-check before production enablement.

## Files

- `crates/ovvc-crypto/src/signature.rs`: envelope, scheme enum, encoder,
  decoder, Ed25519 and ML-DSA-65 backends, hybrid keypair, refusal errors.
- `crates/ovvc-crypto/src/lib.rs`: module docs and exports.
- `crates/ovvc-crypto/Cargo.toml`: adds the `ml-dsa` workspace dependency.
- `Cargo.toml`: pins `ml-dsa = 0.1.3` and optimises its crate tree for dev/test.

## Alternatives considered

1. **Write ML-DSA by hand.** Rejected. A hand-written lattice signature is not
   reviewable here and has no business protecting event authenticity.
2. **Vendor a crate from a URL.** Rejected. No audit trail; the registry
   `ml-dsa` crate is now available and pinned instead.
3. **Send a zero-length ML-DSA part now.** Rejected. It would make the wire
   format look hybrid while the security stays classical, and it would train
   verifiers to accept a meaningless part.
4. **Wait for `ml-dsa` and do the envelope at the same time.** Rejected. The
   envelope is small, independently testable, and fixes the wire format now so
   the backend pass is isolated.
5. **Change `ovvc-core` event signing in this lane.** Rejected by scope. The
   event log and identity need a versioned migration of their own.
