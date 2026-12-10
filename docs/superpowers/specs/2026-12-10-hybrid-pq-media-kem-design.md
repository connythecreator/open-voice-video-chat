# Hybrid post-quantum media keys

Date: 2026-12-10
Status: implemented on the `voice-pq` branch; the null-audio workspace gate, the
Windows MSVC cross-check and the skip-live-audio feature-wiring audit passed on
2026-12-11

## Intent

A passive recorder can keep the media ciphertext today and decrypt it later
with a quantum computer. The media keys must therefore come from a hybrid
classical and post-quantum key agreement, not from X25519 alone.

This pass upgrades the per-call media key agreement to X-Wing, which combines
X25519 and ML-KEM-768, and adds explicit key confirmation so a wrong key fails
before media is accepted. The media packet wire format, the 48 kHz audio path,
the topologies and the frontend layout do not change.

Hybrid signatures for events, identity, invites and control frames are a
separate migration. They need a new identity and event version because
`AuthorId` is the Ed25519 key and the event signature is a fixed 64-byte
Ed25519 signature. This pass does not change either. That residual risk is
recorded in section 8.

## Goals

- Per-call and per-epoch hybrid KEM: X25519 plus ML-KEM-768 through X-Wing.
- Both components contribute. A failure or mismatch in either aborts the
  handshake. There is no classical-only fallback.
- Bind the full transcript (call, epoch, both authors, both encapsulation keys
  and the ciphertext) in the key derivation.
- Confirm the derived key explicitly before media is accepted.
- Version the control plane and the media key schedule. An older peer is
  refused at the boundary.
- Test with the null audio backend only. The user is in a call, so no test in
  this pass may open the microphone or a capture device.

## Non-goals

- Hybrid Ed25519 plus ML-DSA signatures for events, identity, invites or
  control frames. Separate identity and event version. `ml-dsa` 0.1.3 is
  available and pure Rust for that later pass.
- A per-message ratchet. The key schedule stays per epoch.
- Post-quantum Noise, DTLS or SRTP at the transport layer. Media is end-to-end
  encrypted above the transport, so the transport carries ciphertext.
- Group keys, topology changes, codec changes, video changes or a new optional
  server.
- A fallback to X25519-only for a peer that lacks the new control version.

## Threat model

- **Harvest now, decrypt later.** A recorder plus a future quantum computer.
  X-Wing protects the shared secret as long as either X25519 or ML-KEM-768
  holds.
- **Active attacker at call time.** Still gated by the Ed25519-signed control
  frames. A future quantum attacker could forge those signatures and substitute
  an encapsulation key. Hybrid signatures close that gap in a later pass.
- **Compromised endpoint, microphone or daemon.** Out of scope.
- **Relay or transport observer.** Sees ciphertext and metadata. The media
  protection is above the transport.

## Construction

Use `x-wing` 0.1.1 from RustCrypto, which matches the X-Wing draft 06. It is
pure Rust, Apache-2.0 or MIT, Rust 1.85, and has no native build tooling. The
sizes are fixed by the crate:

| Item | Bytes |
| --- | --- |
| Encapsulation key | 1216 |
| Ciphertext | 1120 |
| Decapsulation key | 32 |
| Shared secret | 32 |

The crate has never been independently audited. Section 8 records that risk.

### Handshake

Each member generates one X-Wing keypair per call epoch.

1. A member publishes `VoiceKey { channel_id, epoch, encapsulation_key }`.
2. For each pair, exactly one side encapsulates: the lexicographically smaller
   `AuthorId` encapsulates to the larger, in every topology. The hub is not
   used as the tie-break even in a star. During a takeover two peers can
   disagree about the hub for a moment; if each decides from its own snapshot,
   both can encapsulate at the same epoch, leaving two transcripts and a
   confirmation mismatch. Author order is common knowledge from the first
   frame and cannot disagree.
3. The encapsulator sends `VoiceKeyCiphertext { channel_id, epoch, to,
   ciphertext }`. The receiver decapsulates.
4. Both sides derive the directional media keys from the shared secret and the
   transcript, then send `VoiceKeyConfirm { channel_id, epoch, to, tag }`.
5. Media is accepted only after the peer's confirmation tag verifies.

A hub change, epoch change, rejoin or rekey generates a new keypair, drops the
old peer state and repeats the handshake. A same-epoch hub change rotates the
local secret as well as clearing the peers. A confirmation mismatch is a
`Security` error. The media for that call is dropped and the call is stopped or
rekeyed, never continued with the old key. A lost confirmation is retried on a
bounded timer and on a media refusal or resync, up to a small fixed count, then
reported as `Operational`. A reordered confirmation is accepted once.

### Transcript and KDF

```text
transcript = BLAKE3::derive_key(
  "ovvc/media/transcript/v2",
  call_id || epoch_be || first_author || second_author ||
  encapsulation_key_first || encapsulation_key_second || ciphertext
)

material = shared_secret || transcript || direction_label
key = BLAKE3::derive_key("ovvc/media/v2", material)
```

The direction labels are `ovvc/media/dir/v2/first-to-second` and
`ovvc/media/dir/v2/second-to-first`. Authors are sorted bytewise. The
ciphertext is the same on both sides, so it binds the KEM transcript. The
stream key label moves from `ovvc/rtp/stream/v1` to `ovvc/rtp/stream/v2`, so
the new pairwise material has a new domain.

Confirmation:

```text
tag = BLAKE3::keyed_hash(
  shared_secret,
  "ovvc/media/confirm/v2" || transcript || sender_direction
)
```

The tag is compared with `subtle::ConstantTimeEq`. Add `subtle` as a direct
dependency, because it is already in the dalek tree but the project must not
rely on a transitive crate for a security primitive. The shared secret and the
derived keys are zeroized. The sender direction is `first-to-second` or `second-to-first`, so a reflected
confirmation cannot satisfy the peer's expected tag. The confirmation tag is
not a media key and is never reused.

## Keyring state

`ovvc-crypto::MediaKeyring` owns one X-Wing keypair per epoch and one handshake
state per peer:

- peer encapsulation key, optional
- ciphertext, optional
- shared secret, optional
- directional ciphers, optional
- confirmed flag

New or changed methods:

- `MediaKeypair::generate`, `encapsulation_key`, `decapsulate`.
- `encapsulate_for(author, epoch) -> ciphertext` when the local side is the
  encapsulator.
- `install_peer_key(author, epoch, encapsulation_key)`.
- `install_ciphertext(author, epoch, ciphertext)` on the receiver.
- `confirmation_tag(author, epoch)` and `verify_confirmation(author, epoch,
  tag)`.
- `encrypt_for`, `decrypt_from` and `stream_*_key` refuse a peer until it is
  confirmed.

`adopt_hub`, `remove_peer`, `clear` and epoch rotation keep their current
meaning. A hub change at the same epoch calls `rotate_secret` as well as
clearing the peer state, so the old hub's leaf keys do not survive.
`MEDIA_KEY_VERSION` moves from 1 to 2. The compile-time assert in
`crates/ovvc-crypto/src/lib.rs` that pins the constant to 1 must change in the
same commit, or the build stops.

## Control frames

`CONTROL_VERSION` moves from 10 to 11. These frames are appended after
`VoiceQuality`:

```text
VoiceKey {
  channel_id: ChannelId,
  epoch: u32,
  encapsulation_key: Vec<u8>,   // exactly 1216
}

VoiceKeyCiphertext {
  channel_id: ChannelId,
  epoch: u32,
  to: AuthorId,
  ciphertext: Vec<u8>,          // exactly 1120
}

VoiceKeyConfirm {
  channel_id: ChannelId,
  epoch: u32,
  to: AuthorId,
  tag: [u8; 32],
}
```

Validation: exact key and ciphertext lengths, non-zero epoch, `to` is another
call member, the session matches the channel, the frame is signed by a call
member. `VoiceKey` stays broadcast. `VoiceKeyCiphertext` and `VoiceKeyConfirm`
are addressed to one peer through a `voice_key_target` helper, following the
existing `rtc_target` and `nat_target` pattern. Add both variants to
`voice_channel()` and route them in `broadcast_outcome` through that helper. The old
X25519-only `VoiceKey` shape is replaced, so an older peer is refused by the
control version.

## Daemon

- `VoiceJoin` starts the epoch, publishes the encapsulation key and clears the
  old peer handshake state.
- `handle_remote_voice_key` installs the peer key. If the local side is the
  encapsulator, it encapsulates and sends the ciphertext.
- `VoiceKeyCiphertext` decapsulates, derives and sends the confirmation.
- `VoiceKeyConfirm` verifies, marks the peer confirmed and allows media.
- `VoiceQuality`, heartbeat profiles, hub adoption, rekey, rejoin and resync
  keep their current rules. The handshake keeps the existing `sync_call_crypto`
  and `plan_epoch_update` path and the remote-advance cap. A peer far ahead or a
  repeated key is handled there, not bypassed.
- A decapsulation or confirmation failure is a `Security` report. Media for
  that call is dropped and the audio service stops, matching the empty-profile
  policy.
- The capability report gains `CAP_PQ_HYBRID` in `DAEMON_CAPABILITIES` and the
  registry test in `ovvc-ipc`.
- `VoiceAudioStats` gains `media_key_schedule: MediaKeySchedule` (a typed enum
  with `X25519V1` and `XWingV2`) and `key_confirmed: bool`. In a star,
  `key_confirmed` is true only when every media peer the local member exchanges
  media with is confirmed. The expert line shows `keys x-wing confirmed` when
  all are confirmed and the confirmed count otherwise.
- `IPC_PROTOCOL` moves to 11.0 and `IPC_VERSION` to 27. The rest of the stats
  shape is unchanged.

## Versioning and compatibility

| Surface | Old | New |
| --- | --- | --- |
| `CONTROL_VERSION` | 10 | 11 |
| `MEDIA_KEY_VERSION` | 1 | 2 |
| `IPC_PROTOCOL` | 10.0 | 11.0 |
| `IPC_VERSION` | 26 | 27 |
| `EVENT_VERSION` | 2 | 2 |

The event log, the identity, the invites and the media packet wire format do not
change. A peer with control 10 is refused at the handshake. There is no silent
classical fallback.

## Dependency and risk

`x-wing = { version = "=0.1.1", features = ["getrandom", "zeroize"] }` with the
default features off otherwise. It pulls `ml-kem`, `x25519-dalek`, `sha3`,
`rand_core` and `zeroize`, all pure Rust. Pin the exact version. Record it in
`DEPENDENCIES.local.md` and `SECURITY.md`.

The crate has never been independently audited. The owner accepts that risk for
this pass. Mitigations: pin the version, add the X-Wing known-answer tests,
keep the hybrid combiner inside the crate, add a release gate to re-check the
crate audit status, and do not enable `hazmat` in production builds.

## Failure behaviour

- Wrong key or ciphertext size, wrong epoch, wrong channel session, or a target
  who is not in the call: `Security` error, drop the frame.
- Decapsulation failure: `Security` error, no media.
- Confirmation mismatch or timeout: `Security` or `Operational` error, drop the
  media and stop or rekey the call.
- No fallback to X25519-only.
- The existing media replay window and counter checks remain.

## Tests

All tests use the null audio backend. No test opens the microphone or a capture
device in this pass.

- X-Wing encapsulate and decapsulate agree, and the crate constants match
  1216, 1120 and 32.
- A transcript mutation changes the keys. Wrong call, epoch, author order or
  ciphertext fails.
- Confirmation tags match, a wrong tag fails, and the comparison is constant
  time.
- Keyring: pending key, pending ciphertext, confirmed, rekey, rejoin, hub
  change, remove peer, and media refusal before confirmation.
- Control frames: round-trip, size and target validation, version 11, session
  binding.
- Daemon: two-daemon null-backend direct and star handshakes, pairwise
  encapsulation, confirmation, rekey, rejoin, media refused before confirmation,
  and a decapsulation failure stopping the call.
- Frontend expert block shows `keys x-wing` and the confirmation state.
- Windows MSVC cross-check, workspace tests and clippy.
- The feature-wiring audit gains `OVVC_SKIP_LIVE_AUDIO=1` and skips the entire
  live branch: no pipewire build, no pipewire capability report and no live
  probe. It prints `skip: live audio`, keeps the null probe, the two-daemon
  null tests and config validation, and exits 0. The live branch is rerun only
  when the user clears the call constraint.

## Alternatives considered

1. **X25519 plus a hand-written ML-KEM combiner.** Rejected. Use the standard
   X-Wing construction rather than a local combiner.
2. **ML-KEM alone.** Rejected. The hybrid property is the point, because
   ML-KEM is newer and the classical component is the hedge.
3. **Hybrid signatures in the same pass.** Deferred. It changes the identity
   file, `AuthorId` binding, event signature length and every verifier. The
   harvest-now threat is a key-agreement problem, and the signature migration is
   a separate protocol version with its own spec.
4. **Post-quantum Noise or DTLS.** Deferred. Media is end-to-end encrypted
   above the transport, so the transport carries ciphertext.

## Open questions

- Keep the old X25519-only `VoiceKey` variant for decoding, or replace it and
  rely on the version bump? Recommendation: replace it, because the control
  version already refuses an older peer and a dead variant invites misuse.
- Should confirmation be a separate frame or a field on the ciphertext frame?
  Recommendation: separate, so the receiver can confirm before it accepts any
  media and so a lost confirmation can be retried without rekeying.
- Does the frontend need a new stats field, or can it infer the schedule from
  the capability report? Recommendation: add the two stats fields, because the
  expert block must show the actual confirmed state, not a compile-time guess.
