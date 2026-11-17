# str0m Media Transport Design

**Status:** Proposed

**Date:** 2026-11-17

**Branch:** `integrate/ring-free`

## Intent

Replace the `webrtc`/`rtc` media stack in `crates/ovvc-rtc` with str0m's
sans-IO WebRTC implementation and its pure-Rust `rust-crypto` backend, so
`ring` disappears from the workspace once the pure-Rust Opus and Noise work is
included. Keep the `RtcManager` public API, the signalling shape and the
end-to-end media encryption unchanged, so `ovvc-daemon` and the audio engine
need no changes.

## Why

`webrtc 0.21.1` and its `rtc` crates pull `ring` through `rtc-crypto`, `rcgen`,
`rustls` and `rustls-webpki`. `ring` needs a C compiler and blocks a pure-Rust
build. `str0m 0.25` with `default-features = false, features = ["rust-crypto"]`
uses `str0m-rust-crypto`, which is pure Rust and uses RustCrypto plus `dimpl`.

## Goals

* `ovvc-rtc` depends on `str0m` with the `rust-crypto` feature and no longer
  depends on `webrtc`, `rtc`, `bytes` or `async-trait`.
* The `RtcManager` public surface stays: `new`, `ensure_peer`, `on_signal`,
  `send_audio`, `send_audio_to`, `stats`, `ingest_rtp_payload`,
  `last_wire_payload`, `remove_peer`, `close`, and the keyring methods.
* One audio media line per peer, frame mode, with the Opus payload passed
  through unchanged.
* The existing per-payload E2EE behaviour is preserved: a missing key, a wrong
  epoch, a replay or a tampered frame is a counted drop, never plaintext.
* The offerer rule, negotiation retry and backoff, failure isolation,
  loopback and LAN candidate filtering, and the event shapes are preserved.
* The behaviour tests in `tests/loopback.rs` are ported, and a two-machine call
  is run before merge.
* `cargo tree -i ring` on the combined pure-Rust branch has no `ovvc-rtc`
  path.

## Non-goals

* STUN and TURN. str0m has no STUN or TURN client and no NIC enumeration.
  This phase gathers host and loopback candidates only. `RtcConfig` keeps the
  `ice_servers`, `turn_username`, `turn_credential` and `force_relay` fields
  for compatibility, but `validate` rejects a non-empty `ice_servers` or
  `force_relay` with a clear `RtcError::Config`, so a caller is never silently
  promised NAT traversal that does not exist. A follow-up design will add
  server-reflexive and relay candidates.
* IPv6 candidate gathering, video, data channels and mDNS.
* Browser interoperability.
* Bitrate control through the RTP sender. str0m frame mode does not expose the
  old `RTCRtpEncodingParameters::max_bitrate`, so the Opus encoder's
  `audio_bitrate_kbps` remains authoritative. The config field stays for
  compatibility but no longer caps the RTP sender.

## Constraints

* Rust 1.95 workspace floor.
* `ovvc-daemon` and `ovvc-audio` must keep their public calls.
* The signal wire (`RtcSignal`) and the signed control-frame key exchange stay
  the same.
* The pure-Rust Opus and libp2p-noise work is already on this branch, and the
  final branch must not regress it.
* Real verification: two daemon processes on one machine and a two-machine
  call over a LAN.

## Approach

Each remote author gets a driver task that owns one `str0m::Rtc` and one UDP
socket. The manager keeps a map of `PeerHandle` values, each with a command
channel and shared state. The driver is the only owner of the `Rtc`, so the
sans-IO loop is single-threaded and lock-free.

`PeerCommand`:

* `ApplyOffer(SdpOffer)`
* `ApplyAnswer(SdpAnswer)`, with the pending offer kept in the driver
* `AddCandidate(Candidate)`
* `WriteMedia { payload: Vec<u8>, frame_ms: u16 }`
* `Stats(oneshot::Sender<RtcPeerStats>)`
* `Close(oneshot::Sender<()>)`

The driver delivers `RtcEvent::Signal`, `RtcEvent::Media` and `RtcEvent::Error`
through the existing channel. The manager builds `RtcStats` snapshots on
demand.

The driver loop:

1. Wait for a command, a UDP packet, or the next str0m timeout.
2. Feed exactly one input to the `Rtc`.
3. Drain `poll_output` until `Output::Timeout`, sending `Output::Transmit` on
   the socket and translating `Output::Event` into `RtcEvent` values.
4. Repeat.

Signalling:

* Offerer, the lower `AuthorId`: `sdp_api().add_media(Audio, SendRecv, None,
  None, None)`, then `apply()` gives `(SdpOffer, SdpPendingOffer)`. Send
  `offer.to_sdp_string()` and keep the pending offer in the driver.
* Answerer: parse with `SdpOffer::from_sdp_string`, call
  `sdp_api().accept_offer(offer)` and send `answer.to_sdp_string()`.
* Answer: parse with `SdpAnswer::from_sdp_string`, then
  `sdp_api().accept_answer(pending, answer)`.
* Candidates: validate the address as today, parse with
  `Candidate::from_sdp_string`, then `rtc.add_remote_candidate`.
* Local candidates: enumerate the allowed interface addresses with `if-addrs`,
  bind one UDP socket per peer, and add `Candidate::host(addr, "udp")` for each
  address using the socket's port. Loopback is added only when configured.

Media:

* Send: cache the negotiated Opus `Pt` from `writer.payload_params()` where
  `params.spec().codec == Codec::Opus`, and increment a per-peer
  `MediaTime::new(samples, Frequency::FORTY_EIGHT_KHZ)` by `frame_ms * 48`
  before `writer.write(pt, Instant::now(), media_time, ciphertext)`.
* Receive: `Event::MediaData(data)` gives `seq = data.seq_range.start()` as a
  `u16` and `timestamp_ms = data.time.numer() * 1000 / data.time.denom()`,
  then the existing `TrackReader::deliver` path runs unchanged.
* `ingest_rtp_payload` keeps its signature and feeds the same delivery path
  without a live `Rtc`.

State and stats:

* `PeerState` maps `IceConnectionState` to the existing strings: `new`,
  `connecting`, `connected`, `disconnected`, `failed` and `closed`.
* `Event::PeerStats` fills `rtt_ms`, `packets_lost`, `bytes_sent` and
  `bytes_received`. `relayed` stays in the public shape but is `false` in this
  phase, because host candidates are the only candidates.

## Alternatives considered

1. Patch `rtc-crypto` and `rtc-dtls` to RustCrypto and keep `webrtc`. Less API
   churn, but a fork of the whole WebRTC stack with no upstream support.
2. Keep `webrtc` for the media path and accept `ring`. Rejected because the
   goal is a pure-Rust build.
3. Implement STUN and TURN in this phase. Rejected as too large for the first
   working swap, so it gets its own design.

## Risks

* NAT traversal regression is the main one. Host-only means calls work on a
  LAN or between publicly reachable peers, not across a typical home NAT. The
  config rejection makes that limitation explicit.
* Pure-Rust crypto is slower than ring per operation. Measure handshake and
  audio CPU on the target machines.
* str0m's frame-mode timestamp and sequence handling differs from webrtc-rs.
  The receive path must preserve the jitter buffer's ordering assumptions.
* `RtcPeerStats.relayed` is no longer meaningful in this phase.
* The `RtcManager` API is large, and a mechanical rewrite risks losing the
  missing-key rate limit, the pending-candidate cap or the retry backoff. The
  ported tests must pin each one.

## Verification

* Unit tests for candidate filtering, media time conversion and config
  rejection.
* `crates/ovvc-rtc/tests/loopback.rs` with two real managers over loopback UDP.
* `cargo test -p ovvc-rtc`, `cargo test -p ovvc-daemon --test audio_e2e`.
* `cargo tree -i ring` has no `ovvc-rtc` path.
* Two-machine LAN call with audio both ways, then a run behind a NAT to record
  the expected host-only failure.
