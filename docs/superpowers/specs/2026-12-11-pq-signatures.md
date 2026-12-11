# Hybrid post-quantum signature envelope

Date: 2026-12-11
Status: envelope and Ed25519 backend implemented on `pq-signatures`. **No
post-quantum signature is produced or verified.** The ML-DSA-65 backend is
declared and refused.

## Intent

Event signatures are Ed25519 only. A passive attacker can record an event
today and, with a future quantum computer, forge a signature under an
`AuthorId` that is just an Ed25519 public key. That is the "harvest now, forge
later" signature risk.

The media KEM was already upgraded to X-Wing (X25519 + ML-KEM-768, merged
`03b3e25`). Signatures are the remaining classical-only part of the protocol.
This pass ships the envelope that will carry a hybrid signature, plus the
Ed25519 backend and the refusal machinery. It deliberately does **not** ship an
ML-DSA backend, because the RustCrypto `ml-dsa` crate is not available in this
environment: there is no registry copy and crates.io returns 403 for it.

The point of this pass is that adding ML-DSA later is a backend change, not
another wire change. Today a future hybrid signature is structurally accepted
by the decoder and refused by verification. It is never silently trusted.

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
| `2` | ML-DSA-65 (FIPS 204) | `ml-dsa-65` | declared, unavailable | 3309 (future) |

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

pub fn available_schemes() -> &'static [SignatureScheme]; // [Ed25519]
pub fn scheme_available(scheme: SignatureScheme) -> SignatureResult<()>;
pub fn sign_hybrid(key: &SigningKey, message: &[u8]) -> HybridSignature;
pub fn verify_hybrid(
    key: &VerifyingKey,
    message: &[u8],
    signature: &HybridSignature,
) -> SignatureResult<()>;
```

- `SignatureScheme::as_str()` returns `ed25519` or `ml-dsa-65`. `from_id` is a
  stable inverse for the two declared ids.
- `available_schemes()` returns exactly `[Ed25519]`.
- `scheme_available(Ed25519)` is `Ok`. `scheme_available(MlDsa65)` is the stable
  error `signature scheme unavailable: ml-dsa-65`.
- `sign_hybrid` iterates `available_schemes()` and emits one Ed25519 part. It
  cannot emit an ML-DSA-65 part or a placeholder.
- `verify_hybrid` verifies **every** declared part. It refuses an empty part
  list, a duplicate scheme, an empty part, an unavailable scheme and an
  unknown scheme id. A single failing part fails the whole signature.
- Ed25519 verification uses `ed25519-dalek` 2.2's `verify_strict` on the full
  64-byte body. The crate does not implement or reimplement Ed25519, and the
  verification does not branch on secret key bytes.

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
| Ed25519 verification failure | `signature verification failed` |
| Declared but unavailable scheme | `signature scheme unavailable: ml-dsa-65` |

The encoder applies the same duplicate, empty and size checks as the decoder,
so a signature that cannot be decoded is also not produced. Construction of
`HybridSignature::new` remains infallible so a future two-part signature can be
built for testing before a backend exists; verification is the trust gate.

## What this pass proves

- Ed25519 through `sign_hybrid` verifies through `verify_hybrid`.
- Flipping one signature byte fails with `signature verification failed`.
- Flipping one message byte fails with the same error.
- A canonical envelope round-trips byte-for-byte.
- Empty part lists, duplicate schemes, unknown scheme ids, truncated input,
  trailing bytes and over-long input are each rejected with a distinct,
  stable error.
- A hand-built `[Ed25519, MlDsa65]` signature encodes and decodes structurally
  (both schemes are known and length-delimited), but `verify_hybrid` refuses it
  with `signature scheme unavailable: ml-dsa-65`. A future hybrid is therefore
  neither a parse error nor falsely trusted.
- `available_schemes()` is exactly `[Ed25519]`.

Evidence was produced with a temporary example under
`crates/ovvc-crypto/examples/` and the example was deleted before commit. The
transcript is in the commit report. No test was added or run in this pass.

## What is blocked, and why

**No post-quantum signature exists in this build.** Concretely:

1. The RustCrypto `ml-dsa` crate is not present in the local registry and
   crates.io returns 403. It cannot be added without network access to a
   registry copy that does not exist here.
2. Hand-writing ML-DSA is not acceptable for a security primitive. It would
   be unaudited, unreviewed and almost certainly wrong on side channels.
3. Vendoring an unaudited ML-DSA crate is out of scope and would bypass the
   project's dependency review.
4. Emitting an empty or dummy ML-DSA part would make the signature *look*
   post-quantum while providing no post-quantum security. That is worse than
   Ed25519 alone, because it would hide the remaining risk.

Consequences today:

- Event, invite, identity and control-frame signatures remain Ed25519 only.
- The harvest-now, forge-later risk for signatures is **not** closed.
- Media key agreement is hybrid post-quantum already; media confidentiality is
  protected, but the signed control frames that authorise a media key are
  still Ed25519.
- `ovvc-core` is untouched, so `AuthorId`, the identity file and the event
  signature stay as they are in this lane.

## Exact steps to fill the ML-DSA backend

Do these when a reviewed, available `ml-dsa` crate exists. The envelope does
not change.

1. **Add the dependency.** Add `ml-dsa` to `[workspace.dependencies]` in the
   root `Cargo.toml` with an exact pin and no `hazmat` feature in release
   builds, then add `ml-dsa.workspace = true` to
   `crates/ovvc-crypto/Cargo.toml`. Record the version and audit status in
   `SECURITY.md` and the dependency notes.
2. **Pick the parameter set.** Use ML-DSA-65 (FIPS 204) to match the declared
   id `2`. Its signature body is 3309 bytes and its verifying key is 1952
   bytes. Do not silently choose ML-DSA-44 or ML-DSA-87 under the same id.
3. **Implement `sign_hybrid`.** In the `SignatureScheme::MlDsa65` arm, sign the
   same `message` with the ML-DSA-65 signing key and push a
   `SignaturePart { scheme: MlDsa65, bytes }`. The part order should follow
   `available_schemes()`, with Ed25519 first for a stable byte layout.
4. **Implement `verify_hybrid`.** Replace the refusal arm with an ML-DSA-65
   verification. Parse the body with an explicit 3309-byte length check
   (reject other lengths as `signature part has the wrong length`), verify
   against the ML-DSA public key, and map failure to
   `signature verification failed`. Every declared part must still verify.
5. **Publish the scheme.** Add `MlDsa65` to the `AVAILABLE` slice in
   `available_schemes()`. `scheme_available` then needs no ML-DSA refusal arm;
   the compiler will force the decision when the enum changes.
6. **Carry the PQ key.** A hybrid *signature* needs a hybrid *identity*. This
   is the `ovvc-core` change intentionally excluded here:
   - extend the identity file and event signature with the 1952-byte ML-DSA-65
     verifying key and the 3309-byte signature body;
   - bump the identity and event version;
   - keep `AuthorId` as the Ed25519 key for compatibility, or introduce a new
     identity version that binds both keys. Do not silently change the
     `AuthorId` derivation;
   - carry both parts through postcard and through every verifier.
7. **Add known-answer tests.** Before enabling the scheme in production, add
   FIPS 204 known-answer vectors, cross-check against an independent
   implementation, and test:
   - sign/verify with both parts;
   - a flipped ML-DSA signature byte fails;
   - a flipped message byte fails;
   - a wrong ML-DSA body length is refused;
   - a missing ML-DSA part fails when the verifier requires both;
   - an Ed25519-only signature is still accepted only by callers that allow
     the classical-only policy.
8. **Keep the envelope version at `1`.** Adding a part does not change the
   layout because bodies are length-delimited and scheme-tagged. Bump the
   version only for an incompatible envelope change, such as a new count width
   or an ordered-part rule.
9. **State the policy.** Decide whether a hybrid verifier requires both parts
   or accepts Ed25519-only from an older peer, and encode that decision at the
   event/identity version boundary. This envelope does not make that policy
   choice.

## Files

- `crates/ovvc-crypto/src/signature.rs`: envelope, scheme enum, encoder,
  decoder, Ed25519 backend, refusal errors.
- `crates/ovvc-crypto/src/lib.rs`: module docs and exports.
- `crates/ovvc-crypto/Cargo.toml`: adds the already-locked
  `ed25519-dalek` workspace dependency.

## Alternatives considered

1. **Write ML-DSA by hand.** Rejected. A hand-written lattice signature is not
   reviewable here and has no business protecting event authenticity.
2. **Vendor a crate from a URL.** Rejected. No audit trail, and the requested
   crate is not available.
3. **Send a zero-length ML-DSA part now.** Rejected. It would make the wire
   format look hybrid while the security stays classical, and it would train
   verifiers to accept a meaningless part.
4. **Wait for `ml-dsa` and do the envelope at the same time.** Rejected. The
   envelope is small, independently testable, and fixes the wire format now so
   the backend pass is isolated.
5. **Change `ovvc-core` event signing in this lane.** Rejected by scope. The
   event log and identity need a versioned migration of their own.
