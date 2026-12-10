# Hybrid post-quantum media keys implementation plan

> **For agentic workers:** use `superpowers:subagent-driven-development` or
> `superpowers:executing-plans` task by task. OpenCode is the proof checker and
> does not write these tests. Claude implements and runs the null-audio checks.

**Goal:** Replace the per-call X25519 media key agreement with X-Wing
(X25519 plus ML-KEM-768), bind the full transcript, confirm the key before
media is accepted, and version the control plane and key schedule.

**Spec:** `docs/superpowers/specs/2026-12-10-hybrid-pq-media-kem-design.md`

## Global constraints

- `x-wing = { version = "0.1.1", features = ["getrandom", "zeroize"] }`, pure
  Rust, pinned. No `hazmat` in production.
- `CONTROL_VERSION` 10 to 11, `MEDIA_KEY_VERSION` 1 to 2, `IPC_PROTOCOL` 10.0
  to 11.0, `IPC_VERSION` 26 to 27. `EVENT_VERSION` stays 2. The IPC major
  moves because `VoiceAudioStats` changes shape.
- Hybrid signatures, the per-message ratchet, post-quantum Noise and DTLS, and
  the event identity format are out of scope.
- **No microphone or capture device tests in this pass.** The user is in a
  call. Use the null audio backend. Add `OVVC_SKIP_LIVE_AUDIO=1` to the
  feature-wiring audit and skip its entire live branch: no pipewire build, no
  pipewire capability report and no live probe. Print `skip: live audio`, keep
  the null probe and the two-daemon null tests, and exit 0.
- Keep the media packet wire format, the 48 kHz audio path and the topology
  rules unchanged.
- Every task keeps fmt, clippy, workspace tests and the Windows MSVC
  cross-check green.

## Pre-flight

The media keyring is shared by the WebRTC, custom UDP and libp2p transports, so
Task 2 and Task 3 change one key schedule for all three. No transport code
should need a new key path. If a transport derives keys outside the keyring,
fix that in Task 6 rather than adding a second schedule.

## Task 1: Dependency and known-answer test

**Files:** `Cargo.toml`, `crates/ovvc-crypto/Cargo.toml`,
`crates/ovvc-crypto/src/keys.rs`, `ovvc-local/notes/DEPENDENCIES.local.md`,
`docs/SECURITY.md`.

- Add the exact pinned `x-wing = { version = "=0.1.1", features = ["getrandom", "zeroize"] }` dependency.
- Add a test that asserts `ENCAPSULATION_KEY_SIZE == 1216`,
  `CIPHERTEXT_SIZE == 1120` and the shared secret is 32 bytes.
- Add the X-Wing known-answer or deterministic-RNG test. Use
  `encapsulate_deterministic` only under a dev/test feature. Do not enable
  `hazmat` in the release profile.
- Record the unaudited-crate risk and the release gate in the dependency note
  and `SECURITY.md`.

**Check:** `cargo test -p ovvc-crypto x_wing` and `cargo check -p ovvc-crypto`.

## Task 2: KEM primitives and transcript KDF

**Files:** `crates/ovvc-crypto/src/keys.rs`, `crates/ovvc-crypto/src/lib.rs`,
`crates/ovvc-crypto/src/error.rs`.

- Replace `MediaKeypair` internals with the X-Wing decapsulation key.
- Add `encapsulate_to(peer_ek) -> (ciphertext, shared_secret)` and
  `MediaKeypair::decapsulate(ciphertext) -> shared_secret`.
- Derive the directional keys from `shared_secret || transcript || direction`
  with the `ovvc/media/v2` context. Build the transcript with call id, epoch,
  both authors, both encapsulation keys and the ciphertext.
- Add `confirmation_tag(shared_secret, transcript, sender_direction)` using
  `blake3::keyed_hash` and `ovvc/media/confirm/v2`. The direction makes the two
  tags different, so a reflected frame cannot confirm the peer.
- Zeroize the secret material. Reject wrong sizes, wrong epoch, a low-order
  X25519 component (the crate already rejects it) and a decapsulation failure.
- Bump `MEDIA_KEY_VERSION` to 2 and change the compile-time assert in
  `crates/ovvc-crypto/src/lib.rs` that currently pins it to 1.

**Tests:** round-trip; transcript mutation; wrong call, epoch, author order and
ciphertext; confirmation match and mismatch; constant-time comparison.

**Check:** `cargo test -p ovvc-crypto`.

## Task 3: Keyring handshake state and confirmation gate

**Files:** `crates/ovvc-crypto/src/keyring.rs`,
`crates/ovvc-crypto/src/error.rs`.

- Add per-peer state: optional peer encapsulation key, optional ciphertext,
  optional shared secret, optional ciphers and a confirmed flag.
- Methods: `install_peer_key`, `encapsulate_for`, `install_ciphertext`,
  `confirmation_tag`, `verify_confirmation`.
- `encrypt_for`, `decrypt_from`, `stream_send_key` and `stream_recv_key` refuse
  an unconfirmed peer.
- Keep `adopt_hub`, `remove_peer`, `clear` and epoch rotation. A new hub or
  epoch clears the peer handshake state.
- Add a test for a rekey, a rejoin, a same-epoch hub change that rotates the
  keypair, and a removed peer. Add a test that a wrong confirmation leaves media
  refused, and a test that a lost confirmation is retried and a reordered one is
  accepted once.

**Check:** `cargo test -p ovvc-crypto`.

## Task 4: Control frames and version

**Files:** `crates/ovvc-control/src/frame.rs`,
`crates/ovvc-control/src/session.rs`, `crates/ovvc-daemon/src/control_hub.rs`,
`crates/ovvc-daemon/src/daemon.rs`, tests.

- Replace the X25519 `VoiceKey` payload with the 1216-byte encapsulation key.
- Append `VoiceKeyCiphertext { channel_id, epoch, to, ciphertext }` and
  `VoiceKeyConfirm { channel_id, epoch, to, tag }`.
- Validate exact sizes, non-zero epoch, target is another call member, channel
  session binding, and the voice-channel session id.
- Add a `voice_key_target` helper for the two addressed frames, add both
  variants to `voice_channel()`, and route them to one peer in
  `broadcast_outcome`, following `rtc_target` and `nat_target`.
- Bump `CONTROL_VERSION` to 11 and update the version comment.
- Keep `VoiceQuality`, the heartbeat profile and the existing frame tags.

**Tests:** round-trip, size limits, target validation, session binding, and an
older control version refused.

**Check:** `cargo test -p ovvc-control && cargo test -p ovvc-daemon control`.

## Task 5: Daemon handshake and failure paths

**Files:** `crates/ovvc-daemon/src/daemon.rs`,
`crates/ovvc-daemon/src/control_hub.rs`, `crates/ovvc-daemon/src/main.rs`,
`crates/ovvc-daemon/tests/hybrid_handshake_e2e.rs`.

- On join and rekey, generate a keypair, publish the encapsulation key and
  clear the old handshake state.
- When a peer key arrives, encapsulate if the local author is the
  lexicographically smaller of the pair. Do not use the hub as the tie-break:
  two peers can disagree about the hub during a takeover and both encapsulate
  at one epoch, which produces two transcripts and a failed confirmation.
- On a ciphertext addressed to the local author, decapsulate, derive and send
  the confirmation.
- On a confirmation, verify and allow media. A mismatch is a `Security` error:
  drop media and stop the call audio, matching the empty-profile policy.
- Rekey on a hub change, epoch change and rejoin. A same-epoch hub change
  rotates the local keypair. Keep the resync path and the existing
  `sync_call_crypto` and `plan_epoch_update` logic, including the remote-advance
  cap.
- Do not fall back to X25519-only.

**Tests:** two-daemon null-backend direct and star handshakes; hub
encapsulation; media refused before confirmation; mismatch stops the call;
rekey and rejoin; no live audio.

**Check:** `cargo test -p ovvc-daemon --test hybrid_handshake_e2e --
--test-threads=1` and `cargo test -p ovvc-daemon --test voice_low_e2e --
--test-threads=1`.

## Task 6: Capability, stats and frontends

**Files:** `crates/ovvc-media/src/call.rs`, `crates/ovvc-ipc/src/types.rs`,
`crates/ovvc-daemon/src/daemon.rs`, `crates/ovvc-cli/src/main.rs`,
`crates/ovvc-gui/src/ui.rs`, `crates/ovvc-tui/src/app/voice.rs`, render tests.

- Add `media_key_schedule: MediaKeySchedule` (`X25519V1`, `XWingV2`) and
  `key_confirmed: bool` to `VoiceAudioStats`. In a star, `key_confirmed` means
  every media peer is confirmed.
- Bump `IPC_PROTOCOL` to 11.0 and `IPC_VERSION` to 27. Update the fence test.
- Add `CAP_PQ_HYBRID` to `DAEMON_CAPABILITIES` and the registry test.
- Add `keys x-wing confirmed` to the expert connection block, or the confirmed
  count when not all peers are confirmed. Keep it in the expert line only.
- Update every stats literal in `ovvc-media`, `ovvc-ipc`, `ovvc-daemon`,
  `ovvc-cli`, `ovvc-gui`, `ovvc-tui` and the render fixtures.

**Check:** `cargo test -p ovvc-ipc && cargo test -p ovvc-gui --test render &&
cargo test -p ovvc-tui`.

## Task 7: Transport integration review

**Files:** `crates/ovvc-rtc/src/*`, `crates/ovvc-media/src/*` if needed.

- Confirm WebRTC, custom UDP and libp2p take the stream keys from the same
  confirmed keyring. Fix any separate derivation.
- The media packet wire format does not change.
- Add a test that a sealed packet crosses a two-peer null path only after the
  key is confirmed.

**Check:** `cargo test -p ovvc-rtc && cargo test -p ovvc-media`.

## Task 8: Audit flag, documentation and version tables

**Files:** `scripts/audit-feature-wiring.sh`, `docs/PROTOCOL.md`,
`docs/MEDIA.md`, `docs/SECURITY.md`, `docs/ARCHITECTURE.md`,
`docs/ROADMAP.md`, `CHANGELOG.md`.

- Add `OVVC_SKIP_LIVE_AUDIO=1` to skip the entire live branch: no pipewire
  build, no pipewire capability report and no live probe. Print `skip: live
  audio`, keep the null probe, the two-daemon tests and config validation, and
  exit 0.
- Document X-Wing, the transcript, the confirmation, the version bumps, the
  unaudited-crate caveat and the residual signature risk.
- Update the PROTOCOL version table: control 11, media key schedule 2, IPC
  11.0/27, event 2.
- Mark hybrid media keys as shipped in the roadmap only after the gate passes.
  Keep hybrid signatures and the per-message ratchet as open items.

## Task 9: Full verification, null audio only

Run in order, with no other cargo process:

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo check --target x86_64-pc-windows-msvc --workspace --all-targets --locked
OVVC_SKIP_LIVE_AUDIO=1 scripts/audit-feature-wiring.sh
```

Acceptance: every command exits 0 and the audit reports `skip: live audio`.
No microphone or capture device is opened. The live PipeWire probe is rerun
only when the user explicitly clears the constraint.

## Review focus

1. A classical-only peer must be refused, not downgraded.
2. A wrong encapsulation key, ciphertext, epoch, call or author order must
   change the keys and fail confirmation.
3. A lost or reordered confirmation must not accept media.
4. A hub change, rekey or rejoin must clear the old key and require a new
   confirmation.
5. A decapsulation or confirmation failure must be a security report and stop
   the call audio, not a warning.
