# str0m Media Transport Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the `webrtc`/`rtc` media stack in `ovvc-rtc` with str0m and its pure-Rust crypto backend, keeping the `RtcManager` public API and the E2EE behaviour.

**Architecture:** Each remote author gets a driver task that owns one `str0m::Rtc` and one UDP socket. The manager keeps lifecycle, keyring, retry and stats, and talks to each driver through an mpsc command channel.

**Tech Stack:** Rust 1.95, `str0m` 0.25 with `rust-crypto`, `tokio`, `if-addrs`, RustCrypto.

**Spec:** `docs/superpowers/specs/2026-11-17-str0m-media-transport-design.md`

## Global Constraints

* Rust 1.95 workspace floor.
* `str0m = { version = "0.25", default-features = false, features = ["rust-crypto"] }`.
* Keep the `RtcManager` public methods and the `RtcEvent`, `RtcSignal`, `RtcPeerStats` and `RtcStats` shapes.
* One audio media line per peer, frame mode, Opus payload passed through unchanged.
* No STUN or TURN in this phase. `RtcConfig::validate` rejects a non-empty `ice_servers` or `force_relay` with a clear error.
* The branch already contains the pure-Rust `opus-pure` and vendored `libp2p-noise` work. Do not regress it.
* Two-machine verification is required before merge.

## Review Focus

* A caller configures `ice_servers` or `force_relay` and expects NAT traversal. The phase must fail closed with a clear config error, not silently use host candidates. Tested in Task 10.
* A remote candidate, or an SDP candidate line, names loopback, private, link-local, unspecified or multicast when the config forbids it. It must be refused before it reaches ICE. Tested in Task 2.
* A frame with no key, a wrong epoch, a replay or a tampered tag must be dropped and counted, never emitted as plaintext. Tested in Tasks 7 and 8.
* A candidate or a UDP packet arrives before the offer or answer is applied. It must be buffered or ignored without dropping the peer. Tested in Task 5.
* A peer stalls in checking or connecting. It must be re-offered with the existing backoff, not left forever. Tested in Task 6.

---

### Task 1: Prove the str0m loop and the pure-Rust crypto provider

**Files:**
- Modify: `crates/ovvc-rtc/Cargo.toml`
- Modify: `Cargo.lock`
- Create: `crates/ovvc-rtc/tests/str0m_spike.rs`

**Interfaces:**
- Consumes: nothing from earlier tasks.
- Produces: the dependency versions and the proven offer, answer, candidate and pump pattern that Task 3 follows.

- [ ] **Step 1: Write the failing spike test**

```rust
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_str0m_instances_carry_one_opus_payload_over_udp() {
    str0m::crypto::from_feature_flags().install_process_default();
    // Bind two 127.0.0.1:0 UDP sockets, add one host candidate to each Rtc,
    // exchange an offer and answer with SdpApi, drive both run loops until
    // both are connected, then write b"opus-frame" with Writer::write and
    // assert the other Rtc emits Event::MediaData with the same bytes.
    assert_eq!(received, b"opus-frame");
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p ovvc-rtc --test str0m_spike -v`
Expected: FAIL because `str0m` is not a dependency.

- [ ] **Step 3: Add the dependencies and the pump helper**

Add to `crates/ovvc-rtc/Cargo.toml`:

```toml
str0m = { version = "0.25", default-features = false, features = ["rust-crypto"] }
if-addrs = "0.15"
```

Implement a local `drive` helper in the test that follows the str0m README run loop: `poll_output` until `Output::Timeout`, send `Output::Transmit` on the socket, translate `Output::Event`, then feed one `Input::Receive` or `Input::Timeout` and repeat. Keep the helper in the test file, not in `src/`, because Task 3 owns the production driver.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p ovvc-rtc --test str0m_spike -v`
Expected: PASS. The test must use `str0m-rust-crypto`; do not add a new `ring` edge for str0m. The old `webrtc` path still has its own `ring` edge until Task 11.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/Cargo.toml Cargo.lock crates/ovvc-rtc/tests/str0m_spike.rs
git commit -m "Prove the str0m loop with the pure-Rust crypto provider"
```

---

### Task 2: Move candidate filtering into a focused module

**Files:**
- Create: `crates/ovvc-rtc/src/candidates.rs`
- Modify: `crates/ovvc-rtc/src/lib.rs`
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Test: unit tests in `crates/ovvc-rtc/src/candidates.rs`

**Interfaces:**
- Consumes: `RtcConfig`.
- Produces:
  - `pub(crate) fn validate_remote_candidate(candidate: &str, config: &RtcConfig) -> Result<(), String>`
  - `pub(crate) fn validate_remote_sdp(sdp: &str, config: &RtcConfig) -> Result<(), String>`
  - `pub(crate) fn remote_candidate(candidate: &str) -> Result<str0m::Candidate, String>`
  - `pub(crate) fn filter_local_addresses(addrs: impl IntoIterator<Item = IpAddr>, config: &RtcConfig) -> Vec<IpAddr>`
  - `pub(crate) fn local_host_addresses(config: &RtcConfig) -> Result<Vec<IpAddr>, RtcError>`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn filter_local_addresses_respects_the_config() {
    let addrs = [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
    ];
    let quiet = RtcConfig::default();
    assert_eq!(
        filter_local_addresses(addrs, &quiet),
        vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)), IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))]
    );
    let local = RtcConfig { allow_loopback_candidates: true, ..RtcConfig::default() };
    assert_eq!(filter_local_addresses(addrs, &local), addrs.to_vec());
}
```

Add tests for `validate_remote_candidate` refusing loopback when disabled, private addresses when `allow_lan_candidates` is false, and link-local, unspecified and multicast always, and for `remote_candidate` parsing `candidate:1 1 udp 1 8.8.8.8 5000 typ host`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --lib candidates -v`
Expected: FAIL with unresolved functions.

- [ ] **Step 3: Move the existing address helpers and add enumeration**

Move `validate_candidate`, `candidate_address` and `address_allowed` from `manager.rs` into `candidates.rs`, rename the public entry points to the interfaces above, and add `local_host_addresses` using `if_addrs::get_if_addrs()`. Keep the existing policy: loopback only with `allow_loopback_candidates`, private addresses only with `allow_lan_candidates`, and link-local, unspecified, multicast and broadcast always refused. Update `manager.rs` to call the new module so the old code still compiles.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --lib candidates -v`
Expected: PASS. Run `cargo test -p ovvc-rtc --lib` to confirm the existing tests still pass.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/candidates.rs crates/ovvc-rtc/src/lib.rs crates/ovvc-rtc/src/manager.rs
git commit -m "Move ICE address policy into a candidate module"
```

---

### Task 3: Build the per-peer driver

**Files:**
- Create: `crates/ovvc-rtc/src/peer.rs`
- Modify: `crates/ovvc-rtc/src/lib.rs`
- Create: `crates/ovvc-rtc/tests/peer_loopback.rs`

**Interfaces:**
- Consumes: `candidates::local_host_addresses`, `candidates::remote_candidate`, `candidates::validate_remote_candidate`, the str0m pump pattern from Task 1.
- Produces:
  - `pub(crate) enum PeerState { New, Checking, Connected, Disconnected, Failed, Closed }`
  - `pub(crate) enum PeerCommand { ApplyOffer(SdpOffer), ApplyAnswer(SdpAnswer), AddCandidate(Candidate), WriteMedia { payload: Vec<u8>, frame_ms: u16 }, Stats(oneshot::Sender<RtcPeerStats>), Close(oneshot::Sender<()>) }`
  - `pub(crate) struct PeerHandle` with `state()`, `failed()`, `apply_offer()`, `apply_answer()`, `add_candidate()`, `write_media()`, `stats()`, `close()`
  - `pub(crate) struct MediaCrypto { keys: Arc<RwLock<MediaKeyring>>, decrypt_errors: Arc<AtomicU64> }`, moved from `manager.rs`
  - `pub(crate) async fn spawn_peer(local: AuthorId, remote: AuthorId, call_id: CallId, config: &RtcConfig, event_tx: Sender<RtcEvent>, crypto: MediaCrypto) -> Result<PeerHandle>`

- [ ] **Step 1: Write the failing connection test**

```rust
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_peer_handles_connect_and_report_connected() {
    // Spawn two peers with allow_loopback_candidates = true, exchange the
    // SdpOffer and SdpAnswer through PeerHandle, add each other's loopback
    // candidate, and wait up to five seconds for both states to become
    // PeerState::Connected.
    assert_eq!(left.state(), PeerState::Connected);
    assert_eq!(right.state(), PeerState::Connected);
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p ovvc-rtc --test peer_loopback -v`
Expected: FAIL because `peer` does not exist.

- [ ] **Step 3: Implement the driver**

Implement `peer.rs` with the command channel, the shared state and the loop from Task 1. Install the process crypto provider with `str0m::crypto::from_feature_flags().install_process_default()` before building the first `Rtc`; the provider is process-wide and `OnceLock::set` makes a repeated call harmless. Bind one `tokio::net::UdpSocket` to `0.0.0.0:0` per peer, add a host candidate for each address returned by `local_host_addresses`, and add the loopback candidate only when configured. Enable stats with `set_stats_interval(Some(Duration::from_secs(1)))`. Handle `ApplyOffer` with `SdpOffer::from_sdp_string` and `sdp_api().accept_offer`, `ApplyAnswer` with `SdpAnswer::from_sdp_string` and `sdp_api().accept_answer(pending, answer)`, and `AddCandidate` with `remote_candidate` then `add_remote_candidate`. Leave `WriteMedia` returning `RtcError::Unsupported` and ignore `Event::MediaData` in this task, because Task 8 and Task 7 own those paths.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p ovvc-rtc --test peer_loopback -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/peer.rs crates/ovvc-rtc/src/lib.rs crates/ovvc-rtc/tests/peer_loopback.rs
git commit -m "Add the str0m per-peer driver"
```

---

### Task 4: Move `RtcManager::ensure_peer` onto the driver

**Files:**
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`
- Test: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `PeerHandle`, `spawn_peer`, `RtcEvent`, `RtcSignal`.
- Produces: `RtcManager` keeps `new`, `keyring`, `set_keyring`, `public_key`, `key_epoch`, `install_peer_key`, `remove_peer_key`, `rotate_keyring`, `ensure_peer`, `on_signal`, `send_audio`, `send_audio_to`, `stats`, `ingest_rtp_payload`, `last_wire_payload`, `remove_peer`, `close`. The peer map becomes `HashMap<AuthorId, PeerHandle>`.

- [ ] **Step 1: Write the failing offerer test**

```rust
#[tokio::test]
async fn the_lower_author_offers_and_the_higher_waits() {
    // Two managers, the lower author calls ensure_peer(high) and must emit
    // RtcEvent::Signal { signal: RtcSignal::Offer { .. } }.
    // The higher author calls ensure_peer(low) and must emit no Signal.
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p ovvc-rtc --test loopback_str0m the_lower_author_offers_and_the_higher_waits -v`
Expected: FAIL because the old manager still builds a `webrtc` peer.

- [ ] **Step 3: Replace the peer construction**

In `manager.rs`, replace the `Peer` and `PeerHandler` fields and `build_peer` with `PeerHandle` and `spawn_peer`. Keep the `negotiation` map and the `pending_candidates` map. `ensure_peer` must reap a failed handle, return early for a connected peer, recycle a stalled peer, spawn a new driver, and call `emit_offer` only when `local_author < remote`. The old `tests/loopback.rs` still references the removed webrtc harness, so use `--test loopback_str0m` for the task gates until Task 11 deletes it.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p ovvc-rtc --test loopback_str0m the_lower_author_offers_and_the_higher_waits -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Create peers through the str0m driver"
```

---

### Task 5: Apply offers, answers and candidates

**Files:**
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `PeerHandle::apply_offer`, `apply_answer`, `add_candidate`, `validate_remote_sdp`, `remote_candidate`.
- Produces: `on_signal` accepts `Offer`, `Answer` and `Candidate`; `on_offer` handles the stalled-peer rebuild; `on_answer` applies the answer; `on_candidate` buffers up to `MAX_PENDING_CANDIDATES` until the remote description exists.

- [ ] **Step 1: Write the failing signalling tests**

```rust
#[tokio::test]
async fn two_managers_connect_over_loopback() {
    // Two managers with loopback candidates, install matching media keys,
    // route RtcEvent::Signal between them, and drive both until both report
    // a connected peer in RtcStats.
    assert!(stats.peers.iter().any(|p| p.state == "connected"));
}

#[tokio::test]
async fn a_candidate_before_the_description_is_buffered_and_applied() {
    // Deliver the candidate before the offer and assert the peer still
    // reaches connected once the offer arrives.
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --test loopback_str0m two_managers_connect_over_loopback a_candidate_before_the_description_is_buffered_and_applied -v`
Expected: FAIL because `on_signal` still talks to `webrtc`.

- [ ] **Step 3: Rewrite `on_signal`**

Parse `RtcOffer` and `RtcAnswer` with `SdpOffer::from_sdp_string` and `SdpAnswer::from_sdp_string`, apply the existing `validate_remote_sdp` before parsing, and send the driver commands. Keep the glare rule, the stalled-peer rebuild and the retry schedule. Drain buffered candidates after the answer or offer is applied.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --test loopback_str0m two_managers_connect_over_loopback a_candidate_before_the_description_is_buffered_and_applied -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Apply str0m offers, answers and candidates"
```

---

### Task 6: Preserve retry, failure isolation and close

**Files:**
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `PeerHandle::failed`, `PeerHandle::close`, `PeerState`.
- Produces: `reap_failed`, `recycle_peer`, `drop_peer`, `remove_shared`, `close` and the negotiation backoff all operate on handles.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test]
async fn a_lost_offer_is_reoffered_by_the_reconcile_tick() {
    // Drop the first offer, run ensure_peer again after the negotiation
    // timeout, and assert a second Offer is emitted.
}

#[tokio::test]
async fn a_failed_peer_does_not_break_a_connected_one() { /* one bad handle */ }

#[tokio::test]
async fn close_is_idempotent() { /* close twice */ }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --test loopback_str0m a_lost_offer_is_reoffered_by_the_reconcile_tick a_failed_peer_does_not_break_a_connected_one close_is_idempotent -v`
Expected: FAIL.

- [ ] **Step 3: Rewrite the lifecycle helpers**

Make `drop_peer` remove the handle and await its `Close` acknowledgement, `close` drain the map and await every handle, and `reap_failed` remove a handle whose shared `failed` flag is set. Keep the retry doubling capped at `NEGOTIATION_MAX_DOUBLINGS`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --test loopback_str0m a_lost_offer_is_reoffered_by_the_reconcile_tick a_failed_peer_does_not_break_a_connected_one close_is_idempotent -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Keep negotiation backoff and failure isolation on the driver"
```

---

### Task 7: Port the receive path and `ingest_rtp_payload`

**Files:**
- Create: `crates/ovvc-rtc/src/media.rs`
- Modify: `crates/ovvc-rtc/src/peer.rs`
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/src/lib.rs`
- Test: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `MediaKeyring`, `MediaPacket`, `MediaCrypto`.
- Produces:
  - `pub(crate) fn deliver_media(...) -> DeliverOutcome`, which uses `peer::MediaCrypto` and keeps the same drop and count rules as today
  - `RtcManager::ingest_rtp_payload` and `last_wire_payload` keep their signatures.

- [ ] **Step 1: Write the failing receive tests**

```rust
#[test]
fn ingest_rtp_payload_delivers_a_valid_frame() { /* decrypts and emits RtcEvent::Media */ }

#[test]
fn ingest_rtp_payload_drops_tampered_and_replayed_frames() {
    // The event channel stays empty and decrypt_errors increments.
}

#[test]
fn last_wire_payload_returns_the_ciphertext() { /* not plaintext */ }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --test loopback_str0m ingest_rtp_payload_delivers_a_valid_frame ingest_rtp_payload_drops_tampered_and_replayed_frames last_wire_payload_returns_the_ciphertext -v`
Expected: FAIL because the old `TrackReader` is tied to `webrtc`.

- [ ] **Step 3: Implement the delivery bridge**

Move `MediaCrypto`, `DeliverOutcome` and the decrypt-and-emit logic into `media.rs`. In `peer.rs`, handle `Event::MediaData(data)` by converting `data.seq_range.start()` to `u16` and `data.time.numer() * 1000 / data.time.denom()` to milliseconds, then calling `deliver_media`. In `manager.rs`, `ingest_rtp_payload` calls the same function.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --test loopback_str0m ingest_rtp_payload_delivers_a_valid_frame ingest_rtp_payload_drops_tampered_and_replayed_frames last_wire_payload_returns_the_ciphertext -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/media.rs crates/ovvc-rtc/src/peer.rs crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/src/lib.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Deliver str0m media through the existing E2EE path"
```

---

### Task 8: Port the send path

**Files:**
- Modify: `crates/ovvc-rtc/src/peer.rs`
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `PeerCommand::WriteMedia`, `MediaKeyring::encrypt_for`, `MediaCrypto`.
- Produces: `PeerHandle::write_media` writes the encrypted payload with `Writer::write`; `RtcManager::send_audio_to` validates the packet, encrypts per target, and sends the command. The driver caches the Opus `Pt` from `writer.payload_params()` where `params.spec().codec == Codec::Opus` and advances `MediaTime` by `frame_ms * 48` at `Frequency::FORTY_EIGHT_KHZ`.

- [ ] **Step 1: Write the failing send tests**

```rust
#[tokio::test]
async fn two_managers_carry_an_opus_payload_over_rtp() {
    // Connect two managers, install matching keys, send one MediaPacket from
    // A to B, and assert B receives RtcEvent::Media with the same payload.
}

#[tokio::test]
async fn a_peer_without_a_key_receives_no_media_and_the_sender_reports_once() { /* one error */ }

#[tokio::test]
async fn rotation_drops_old_epoch_media_and_carries_new_epoch_media() { /* epoch 2 flows */ }

#[tokio::test]
async fn send_audio_to_only_targets_the_listed_peers() { /* target B, not C */ }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --test loopback_str0m two_managers_carry_an_opus_payload_over_rtp a_peer_without_a_key_receives_no_media_and_the_sender_reports_once rotation_drops_old_epoch_media_and_carries_new_epoch_media send_audio_to_only_targets_the_listed_peers -v`
Expected: FAIL because `WriteMedia` is unsupported.

- [ ] **Step 3: Implement the write path**

In `peer.rs`, keep a cached `Option<Pt>` and a `MediaTime` in the driver state. On `WriteMedia`, resolve the Opus PT on first use, increment the media time, and call `writer.write(pt, Instant::now(), media_time, payload)`. In `manager.rs`, replace the `webRTC` sample write with `handle.write_media(ciphertext, frame_ms)`. Keep the missing-key rate limit per peer and epoch.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --test loopback_str0m two_managers_carry_an_opus_payload_over_rtp a_peer_without_a_key_receives_no_media_and_the_sender_reports_once rotation_drops_old_epoch_media_and_carries_new_epoch_media send_audio_to_only_targets_the_listed_peers -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/peer.rs crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Write str0m media through the existing E2EE path"
```

---

### Task 9: Carry stats across the driver

**Files:**
- Modify: `crates/ovvc-rtc/src/peer.rs`
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`

**Interfaces:**
- Consumes: `Event::PeerStats`, `Event::MediaIngressStats`, `Event::MediaEgressStats`.
- Produces: `PeerShared` caches `rtt_ms`, `packets_lost`, `bytes_sent` and `bytes_received`; `RtcManager::stats` sends `PeerCommand::Stats` and fills `e2ee`, `key_epoch` and `decrypt_errors` from the keyring.

- [ ] **Step 1: Write the failing stats tests**

```rust
#[tokio::test]
async fn stats_reports_connected_peers_and_bytes() { /* state == "connected", bytes > 0 */ }

#[tokio::test]
async fn relayed_is_false_for_host_candidates() { /* relayed == false */ }

#[tokio::test]
async fn stats_after_close_is_empty() { /* peers.is_empty() */ }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --test loopback_str0m stats_reports_connected_peers_and_bytes relayed_is_false_for_host_candidates stats_after_close_is_empty -v`
Expected: FAIL because the driver does not answer `Stats`.

- [ ] **Step 3: Implement the stats cache and command**

Update the cache in the driver when the stats events arrive, answer `Stats` with a clone, and have `RtcManager::stats` fill the keyring fields. Keep `relayed` in the public shape, set to `false` for host candidates.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --test loopback_str0m stats_reports_connected_peers_and_bytes relayed_is_false_for_host_candidates stats_after_close_is_empty -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/peer.rs crates/ovvc-rtc/src/manager.rs crates/ovvc-rtc/tests/loopback_str0m.rs
git commit -m "Carry str0m peer stats into RtcStats"
```

---

### Task 10: Fail closed on STUN and TURN configuration

**Files:**
- Modify: `crates/ovvc-rtc/src/config.rs`
- Test: `crates/ovvc-rtc/src/config.rs`

**Interfaces:**
- Consumes: `RtcConfig`.
- Produces: `RtcConfig::validate` returns `RtcError::Config` when `ice_servers` is non-empty or `force_relay` is true, with a message that names STUN and TURN as unsupported in this phase.

- [ ] **Step 1: Write the failing config tests**

```rust
#[test]
fn ice_servers_are_rejected_in_the_str0m_phase() {
    let cfg = RtcConfig { ice_servers: vec!["stun:stun.example.org:3478".into()], ..RtcConfig::default() };
    assert!(matches!(cfg.validate(), Err(RtcError::Config(message)) if message.contains("STUN")));
}

#[test]
fn force_relay_is_rejected_in_the_str0m_phase() { /* contains "TURN" */ }

#[test]
fn defaults_remain_valid() { assert!(RtcConfig::default().validate().is_ok()); }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-rtc --lib config -v`
Expected: FAIL because the current validator accepts STUN and TURN.

- [ ] **Step 3: Implement the rejection and update the old TURN test**

Add the checks at the top of `RtcConfig::validate`, after the frame and bitrate checks. The old `a_turn_server_with_credentials_builds_a_peer` test in `tests/loopback.rs` is deleted in Task 11, so do not update it here; the new config tests cover the rejection.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-rtc --lib config -v`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc/src/config.rs
git commit -m "Reject STUN and TURN configuration in the host-only phase"
```

---

### Task 11: Remove the old stack and finish the loopback suite

**Files:**
- Modify: `crates/ovvc-rtc/Cargo.toml`
- Modify: `crates/ovvc-rtc/src/lib.rs`
- Modify: `crates/ovvc-rtc/src/manager.rs`
- Modify: `crates/ovvc-rtc/tests/loopback_str0m.rs`
- Delete: `crates/ovvc-rtc/tests/loopback.rs`
- Modify: `Cargo.lock`

**Interfaces:**
- Consumes: everything from Tasks 1 to 10.
- Produces: a crate with no `webrtc`, `rtc`, `bytes` or `async-trait` dependency, and a loopback suite that covers the old behaviour.

- [ ] **Step 1: Write the final failing tests**

Keep the behaviours that are not yet ported: `a_loopback_candidate_is_refused_unless_enabled`, `a_private_candidate_is_refused_when_lan_candidates_are_off`, and `a_candidate_embedded_in_remote_sdp_is_refused`. Convert each to the new manager harness.

- [ ] **Step 2: Run the suite to verify the gaps**

Run: `cargo test -p ovvc-rtc --test loopback_str0m -v`
Expected: FAIL for the tests that still reference `webrtc` or the old harness.

- [ ] **Step 3: Remove the old stack and update the crate docs**

Delete `webrtc`, `rtc`, `bytes` and `async-trait` from `crates/ovvc-rtc/Cargo.toml`. Delete the old `Peer`, `PeerHandler`, `build_peer`, `peer_stats`, `spawn_track_reader` and `TrackReader` code that is no longer referenced. Move `tests/loopback_str0m.rs` to `tests/loopback.rs` and delete the old webrtc harness. Update the crate-level docs in `src/lib.rs` to describe str0m and the host-only phase.

- [ ] **Step 4: Run the full suite and the dependency checks**

Run: `cargo test -p ovvc-rtc -v`
Expected: PASS.

Run: `cargo tree -i ring`
Expected: no `ovvc-rtc` path. On this branch, the output should be empty because the pure-Rust Opus and Noise work is already in place.

Run: `cargo tree -i cmake`
Expected: no packages.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-rtc Cargo.lock
git commit -m "Remove webrtc-rs and finish the str0m loopback suite"
```

---

### Task 12: Document the transport and verify two machines

**Files:**
- Modify: `docs/MEDIA.md`
- Modify: `README.md` if the build prerequisites change
- Modify: `crates/ovvc-rtc/src/lib.rs` if the docs need a final pass

**Interfaces:**
- Consumes: the finished crate.
- Produces: a documented host-only phase and a recorded two-machine result.

- [ ] **Step 1: Update the media documentation**

In `docs/MEDIA.md`, replace the webrtc-rs description with str0m and the `rust-crypto` backend. State that this phase gathers host and loopback candidates only, that STUN and TURN are rejected by `RtcConfig::validate`, and that the follow-up design will add server-reflexive and relay candidates.

- [ ] **Step 2: Run the daemon end-to-end tests**

Run: `cargo test -p ovvc-daemon --test audio_e2e -v`
Expected: PASS, including `audio_media_crosses_two_real_daemons`.

- [ ] **Step 3: Run the two-machine LAN check**

Run: `scripts/e2e-two-machines-lan.sh` on two machines on the same LAN.
Expected: both daemons connect, audio flows both ways, and the script exits 0. Record the output in the task notes or the pull request.

- [ ] **Step 4: Record the host-only NAT result**

Repeat the call with one peer behind a NAT and no STUN or TURN configured.
Expected: the call does not connect over the NAT, and the daemon logs the config rejection if a STUN or TURN server was configured. This is the documented limitation, not a regression.

- [ ] **Step 5: Commit**

```bash
git add docs/MEDIA.md README.md crates/ovvc-rtc/src/lib.rs
git commit -m "Document the str0m host-only media transport"
```

---

## Self-Review

**Spec coverage:** The plan covers the dependency swap (Task 1, Task 11), the manager API (Tasks 4 to 9), candidate gathering and filtering (Task 2), the receive and send paths (Tasks 7 and 8), stats (Task 9), the STUN and TURN non-goal (Task 10), the ported tests (Tasks 4 to 11), the two-machine check (Task 12) and the final `ring` check (Task 11). The docs task covers the design's risk section.

**Step scan:** Each task has a failing test, a run step, a focused implementation step, a passing run and a commit. The implementation steps name signatures and the decisions the tests do not settle. No step asks for an undefined function or a "handle edge cases" body.

**Type consistency:** `PeerState`, `PeerCommand`, `PeerHandle`, `spawn_peer`, `MediaCrypto`, `deliver_media` and the `RtcManager` methods are introduced in the task that first uses them, and later tasks refer to those names. `RtcPeerStats` and `RtcStats` keep their existing public shapes.

**Review Focus:** The five failure modes each have a named test in the task that owns the code: config rejection in Task 10, candidate filtering in Task 2, missing key and replay in Tasks 7 and 8, early candidates in Task 5, and stalled retry in Task 6.

**Proportion:** The plan names the exact interfaces, test names and assertions, and leaves the bodies to the implementer. The only code blocks are the test shapes, the dependency lines and the public signatures.
