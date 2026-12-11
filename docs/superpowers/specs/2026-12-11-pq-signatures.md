# Hybrid post-quantum signature envelope

Date: 2026-12-11
Status: envelope, both backends (Ed25519 and ML-DSA-65) and **event wiring**
implemented on `pq-events`. New events sign with the hybrid envelope and old
64-byte Ed25519 events still verify. Invites and control frames remain
Ed25519-only. The capability `signatures: hybrid-v1` in the daemon report names
the event format; full post-quantum *authenticity* still needs an identity
version that commits the ML-DSA-65 key to the `AuthorId` (see "What remains").

## Intent

Event signatures are Ed25519 only. A passive attacker can record an event
today and, with a future quantum computer, forge a signature under an
`AuthorId` that is just an Ed25519 public key. That is the "harvest now, forge
later" signature risk.

The media KEM was already upgraded to X-Wing (X25519 + ML-KEM-768, merged
`03b3e25`). Signatures were the remaining classical-only part of the protocol.
The RustCrypto `ml-dsa` crate is now available here and pinned at `0.1.3`; a
probe generated `MlDsa65` keys, signed and verified, and reported the expected
`pk=1952`, `sig=3309` sizes. The backend landed first (`34a9599`) behind the
envelope fixed in the earlier pass. This pass wires events to that backend:
new events sign hybrid, old 64-byte events still verify, and the identity file
is unchanged because the ML-DSA-65 key is derived from the same seed.

## Non-goals

- A hand-written ML-DSA implementation.
- Vendoring an unaudited ML-DSA crate into this repository.
- Emitting a zero-length, all-zero or dummy part as a "post-quantum
  signature". Such a part is rejected as empty or as an invalid signature.
- Changing the `AuthorId` derivation, the identity file format or
  `EVENT_VERSION`. The identity file is still the 32-byte Ed25519 seed, and the
  event body is unchanged; only the signature bytes changed.
- Changing invites or control frames: they stay Ed25519-only in this pass.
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
| `3` | ML-DSA-65 verifying key | `ml-dsa-65-verifying-key` | event key carrier | 1952 |

The ids are stable and must never be reused. `SignatureScheme::from_id` maps
all three ids; any other id is an unknown scheme. Id `3` is not a signature: it
carries the author's encoded ML-DSA-65 verifying key inside an *event*
signature, because an `AuthorId` is only an Ed25519 key. It is not in
`available_schemes()`, and `verify_hybrid` refuses it as a signature part
(`no verifying key for signature scheme: ml-dsa-65-verifying-key`).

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

- `SignatureScheme::as_str()` returns `ed25519`, `ml-dsa-65` or
  `ml-dsa-65-verifying-key`. `from_id` is a stable inverse for the three
  declared ids.
- `available_schemes()` returns exactly `[Ed25519, MlDsa65]`, Ed25519 first so
  every earlier Ed25519 wire byte is unchanged.
- `scheme_available` is `Ok` for all three declared schemes. A key-carrier part
  is not a signature part; the verifier refuses it, but the envelope can carry
  it and the event verifier reads it as the key.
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

The vector test is a cross-check against the ML-DSA-65 example keypair shipped
in the `ml-dsa` crate's own `tests/examples` directory (seed `0x00..=0x1f`),
plus a pinned deterministic signature. It is **not** an independent FIPS 204
ACVP known-answer test: the NIST ACVP `keyGen`/`sigGen` JSON is not packaged in
the registry archive. Treat it as a dependency-change detector and a keygen
cross-check; an ACVP run is still required before production enablement.

## Event wiring

The signature backend moved from `ovvc-crypto` to `ovvc-core` (and is
re-exported by `ovvc-crypto`), because `ovvc-crypto` depends on `ovvc-core`:
the event log cannot call a backend that sits above it. The envelope is
unchanged; only its module path and owning crate moved.

### Identity

`Identity` still stores the Ed25519 signing key and still writes the raw
32-byte seed. It also derives `HybridKeypair::from_seed(seed)`, so:

- an identity file written before this change loads and keeps its `AuthorId`;
- it now signs events with both keys, with no file format change;
- the ML-DSA-65 key is deterministic from the same seed, so the same file
  always produces the same post-quantum key.

### Event signature

`SignedEvent::sign_hybrid` writes an envelope with exactly three parts:

```text
01                                   envelope version
03                                   three parts
01 00 40 <64 bytes>                  Ed25519 over the hybrid message
02 0c ed <3309 bytes>                ML-DSA-65 over the hybrid message
03 07 a0 <1952 bytes>                the author's ML-DSA-65 verifying key
```

The hybrid message is
`"ovvc/event/v1-hybrid\0" || canonical_body || "ovvc/event/v1-hybrid-key\0" || ml_dsa_pk`.
Both signature parts cover it. The three-part envelope is 5336 bytes; the two
signature parts alone are 3381, which is why the carried key is the one
additive cost of making a received event verifiable without a key exchange.
`EVENT_VERSION` stays 2 because the body did not change.

The key is carried per event because an `AuthorId` is only an Ed25519 key and
does not reveal an ML-DSA-65 key. Carrying it makes verification work from the
event alone, for import, recovery and a peer that has never seen the author
before. The trade-off is bandwidth and a per-event key decode; see the cost
note below.

### Acceptance rule

`SignedEvent::verify` dispatches on the signature shape:

| Signature | Rule |
| --- | --- |
| exactly 64 bytes | Ed25519 `verify_strict` over `ovvc/event/v1\0 || body` |
| any other shape ≤ 8 KiB | decode the envelope, require exactly the three parts above, verify Ed25519 then ML-DSA-65 over the hybrid message; a missing, duplicated, unknown or invalid part is refused |
| over 8 KiB | `event signature is too large: <n> bytes`, before any decode |

The log scanner applies a structural version of the same rule
(`signature_has_known_shape`) so recovery keeps a mixed log and repair can tell
a valid hybrid record from a torn one.

A release that stops accepting the 64-byte shape is a later switch. It must be
announced in `CHANGELOG.md`; nothing in this build assumes it.

### Cost

A 5,000-event import through `Store::import_event`, measured in the dev/test
profile with the optimised `ml-dsa` crate tree:

| Shape | Total | Per event |
| --- | --- | --- |
| hybrid (Ed25519 + ML-DSA-65 + key) | 20.53 s | 4.11 ms |
| legacy Ed25519 | 1.78 s | 0.36 ms |

The delta is **about 3.75 ms per event**. The raw ML-DSA-65 verification is
about 1 ms; the rest is decoding and expanding the carried 1952-byte key on
every event. The batch path verifies inside the page batch before queueing the
event, so the time is counted. A follow-up can pin the key per author and
decode it once, which would bring the per-event cost back toward the raw
verify figure; this lane did not, because that needs a per-author key table and
a rotation rule.

## What remains before the capability can claim PQ authenticity

`signatures: hybrid-v1` means the event carries and verifies a real ML-DSA-65
part. It does **not** yet mean the post-quantum key is committed to the
`AuthorId`:

- The carried key is authenticated by the Ed25519 part over the same message. A
  future attacker who breaks Ed25519 can still forge a new event with their own
  ML-DSA-65 key and a matching Ed25519 signature, so harvest-now, forge-later
  is narrowed to "an existing event cannot be altered without breaking both
  parts", not closed.
- The fix is an identity version that commits both keys — for example
  `AuthorId = H(ed25519_pk || ml_dsa_pk)` or a signed identity record pinned at
  first sight — plus a key-retention and rotation rule. That changes the
  `AuthorId` derivation, which this lane deliberately did not do.
- The ML-DSA-65 crate is pinned but not independently audited; the vector above
  is an external keygen cross-check and a deterministic regression pin, not an
  ACVP known-answer test.
- Invites and control frames are still Ed25519-only. They need the same dual-read
  treatment at their own version boundary.

## Files

- `crates/ovvc-core/src/signature.rs`: envelope, scheme enum (including the
  `ml-dsa-65-verifying-key` carrier), encoder, decoder, Ed25519 and ML-DSA-65
  backends, hybrid keypair, refusal errors, vectors.
- `crates/ovvc-core/src/model.rs`: `SignedEvent::sign_hybrid`, shape dispatch,
  the hybrid signing message, the size cap and `signature_has_known_shape`.
- `crates/ovvc-core/src/identity.rs`: derives the hybrid keypair from the same
  seed, `sign_body` writes hybrid, `sign_body_legacy` builds the old shape.
- `crates/ovvc-crypto/src/lib.rs`: re-exports the signature API.
- `crates/ovvc-store/src/log.rs`: structural scan accepts both shapes.
- `crates/ovvc-store/tests/pq_events.rs`: mixed-shape reopen and the 5,000-event
  import measurement.
- `crates/ovvc-daemon/src/daemon.rs`: the `signatures: hybrid-v1` report line.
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
