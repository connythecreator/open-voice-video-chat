# Media

ovvc voice is a peer-to-peer audio call with end-to-end encryption. The media
plane is deliberately separate from the durable event log, because a voice
frame is latency-sensitive and worthless once stale. It is also separate from
the control plane, which carries the signed signalling that tells a peer where
to send media and which key to use.

This document describes the shipped v0.1 path, which carries voice and video
over the same encrypted media transports. Camera and screen capture feed a
realtime VP9 encoder, and a late joiner asks for a fresh keyframe.

## Call state and topology

`ovvc-media::VoiceCall` is a transport-free state machine. A daemon feeds it
local actions and remote hints, such as join, leave, state update, heartbeat
and timeout, and turns the resulting `VoiceUpdate` into control frames.

The topology rules are:

* **Two members are always a direct pair.** `topology_for` returns `Mesh` for
  two members under every scope, and the call snapshot leaves the hub unset.
  The election may still name a coordinator, but no media is forwarded.
* **`CallScope::Mesh`** never grows a hub. Every member connects to every
  other member.
* **`CallScope::Auto`** keeps a mesh up to six members, then becomes a flat
  star.
* **`CallScope::Star`** becomes a flat star as soon as a call has three
  members.

A **flat star** has one hub and a set of leaves. A leaf sends its uplink only
to the hub and receives only a downlink from the hub. The hub sends no leaf
another leaf's encrypted frame, and a direct leaf-to-leaf media frame is
dropped before decryption.

The hub policy is part of the signed guild policy. `HubMode` is `Elected`,
`Server` or `None`, and `HubTrust` is `Trusted` or `CiphertextOnly`.
`HubPolicy` carries `allow_mixing`, `allow_video_forwarding` and
`min_trust_tier`. In v0.1 the local daemon advertises trust tier 1, so a
minimum tier above one is rejected, because the alternative is a star with no
eligible hub.

## Hub election

The control plane elects the hub. A candidate advertises a `Priority` with
trust tier, reachability, RTT, upload and download capacity, battery, uptime,
CPU load, memory use, recent failures, core count, hardware encode and decode,
active calls, hub cooldown, worst RTT, loss, unreachable members and the
number of members it measured.

The ranking is deterministic. It compares trust, reachability, unreachable
members, worst RTT, RTT, CPU, hardware encode and decode, upload, download,
cores, active calls, cooldown, loss, battery and uptime, then falls back to the
lower author id. A candidate below an eligibility floor is not ranked, and a
candidate that reports an unreachable member is ineligible because a hub that
some leaves cannot reach cannot serve the call.

The master holds a lease and sends heartbeats. A backup stands by. A bad RTT,
loss or CPU sample starts a health timer, a healthy sample clears it, and only
a breach that lasts the health window replaces the master. Promotion requires
positive liveness after the old lease plus grace, so a claim that was merely
fresh before the master died is not enough. A dead master is removed from the
live candidate list, and an unhealthy master is parked out of both roles for
the health window so it cannot take the role straight back.

The daemon samples CPU, memory, transport throughput, RTT, loss, active calls
and recent failures once per control tick, smooths the noisy fields and feeds
them into `Priority`. On a platform without `/proc`, the sampler degrades to a
conservative value that keeps an idle but healthy machine eligible.

## Packet and codec

Media bypasses the signed event log. A `MediaPacket` carries only the routing
fields a peer needs and a bounded payload.

```text
MediaPacket {
  version: 1,
  kind: Audio | Video | Screen,
  call_id: 16 bytes,
  author: 32 bytes,
  seq: u16,
  timestamp_ms: u64,
  payload: at most 1200 bytes,
}
```

The packet header is 62 bytes. The payload cap is 1200 bytes on both the libp2p
and WebRTC paths. The sequence number is 16 bits on the wire and is extended to
32 bits by the jitter buffer, so it survives the `65535 -> 0` wrap.

The shipped live codec is **48 kHz mono Opus**. The engine accepts 10, 20 or
40 ms frames, and the shipped `voice-standard` profile selects 20 ms at
10 kbps. A decoder is created per remote peer, because each stream has its own
state. A lost packet reaches the decoder as an empty payload, which runs Opus
loss concealment for exactly one frame so the decoder state advances across the
gap.

The shipped tiers are `voice-standard` (Opus 48 kHz encoder, up to fullband,
10 kbps) and `voice-low` (Opus narrowband at 6 kbps), both 20 ms frames. Every
decoder and every capture and playback graph stays at 48 kHz, because an Opus
narrowband packet already decodes at that rate, so no resampler is needed.
The standard tier caps the encoder at fullband but leaves the mode choice to
Opus, so its TOC may name any non-narrowband mode. The receiver maps narrowband
to Low and every wider mode to Standard. Each sender chooses between the tiers
in its allowed set from signed receiver loss reports, and in a star the hub
chooses a profile for each listener, so one weak leaf does not narrow everyone's
mix.
`voice-minimal` (Codec 2 at 2 kbps, push-to-talk only) remains a known
configuration name but has no backend, and the configuration rejects it. The
daemon capability report claims only `opus`.

Camera and screen capture feed a realtime VP9 encoder, and the access units
travel over the same encrypted media transports as voice. The GUI exposes
camera and screen controls in a call, a late joiner asks the capture service
for a fresh keyframe, and the star hub forwards the origin author's frame to
the other leaves. The TUI has no video controls yet. Video is single-layer
VP9; capture uses V4L2 or Media Foundation for the camera and the desktop
portal, FFmpeg or GDI for the screen in the default build. The encoder prefers
a hardware VP9 path (VAAPI or QSV) when the host provides one and falls back to
software `libvpx-vp9`; `Op::GetVideoStatus` reports the encoder and the mode
that actually ran. Video options request an even 480p/720p/1080p size at
15/30/60 fps, the backend reports the mode the driver chose, and the bitrate
ceiling is auto, 1, 2 or 4 Mbps. While the screen is shared, a Linux build with
a PulseAudio or PipeWire monitor captures the default sink, decodes it to
48 kHz mono and sums it into the outgoing Opus stream; the `screen-audio`
capability is advertised only where that path exists.

## Jitter buffer and speaking detection

Each remote stream has a jitter buffer. The default depth is three packets, the
buffer holds at most 256, and a gap longer than eight packets collapses the
playout point instead of synthesising the whole missing run. A duplicate or a
late packet is counted and dropped, and reordering inside the buffer is hidden
from the decoder.

Speaking detection uses frame RMS with hysteresis. A frame at or above -35 dBFS
starts speaking immediately, a frame below -45 dBFS counts towards ending it,
and ten consecutive quiet frames end the flag. Levels in between leave the
state alone, so a quiet word does not flicker the indicator on every frame.

## Encryption and key topology

Every call member generates an ephemeral X-Wing keypair, which is X25519 plus
ML-KEM-768, and publishes the 1216-byte encapsulation key in a signed
`VoiceKey` control frame. The daemon installs a peer's key only after the
frame signature has been verified, because `ovvc-crypto` does not verify
control frames itself.

In a star the hub, and in a direct or mesh call the lower author, encapsulates
to each peer's key and sends the 1120-byte ciphertext in `VoiceKeyCiphertext`.
The receiver decapsulates, derives the directional keys and returns a 32-byte
confirmation tag in `VoiceKeyConfirm`. Media is refused in both directions
until the tag verifies. A classical-only or downgraded peer cannot fall back,
because the schedule carries the full X-Wing key and ciphertext sizes and an
unconfirmed peer has no cipher.

The directional keys come from BLAKE3 over the hybrid shared secret, a
transcript and the direction label, with the context `ovvc/media/v2`. The
transcript binds the call id, the epoch, both authors in canonical order, both
encapsulation keys and the ciphertext. The confirmation is a keyed hash under
`ovvc/media/confirm/v2` that also binds the sender's direction, so a reflected
tag cannot confirm the other side. Media is then sealed with
ChaCha20-Poly1305.

```text
epoch u32 BE | counter u64 BE | ciphertext | tag (16 bytes)
```

The 12-byte header is also the AEAD nonce, so the nonce never repeats while the
send counter does not repeat. Each incoming direction has a 64-counter replay
window, which accepts reordering inside the window and rejects duplicates and
counters that fall too far behind. Keys are per epoch, not a full ratchet.
Rotating the keyring gives forward secrecy for the old epoch, but there is no
per-message ratchet.

The X-Wing crate is 0.1.1, pure Rust under Apache-2.0 or MIT, and has not been
independently audited. It is pinned exactly and recorded in the dependency
note. The signed event log still uses Ed25519, so media keys and media are
post-quantum but the signatures that authenticate keys and events are not.
Hybrid signatures and a per-message ratchet are later work.

`KeyTopology` selects the peers a member needs a key with:

* **`AllPairs`** installs one cipher per other member, which is the mesh rule
  and the two-member direct-pair rule.
* **`Star { hub }`** installs one leaf-to-hub key at each leaf and one key per
  leaf at the hub. No leaf holds a key for another leaf.
* **Ciphertext-only hub.** If the hub policy says the hub cannot decrypt, a
  star falls back to `AllPairs`, because a hub that cannot decrypt cannot
  re-seal for each listener and every leaf must seal per recipient.

The hub re-seals each listener's downlink with that listener's pairwise key, so
a leaf can decrypt only its own mix.

## Transports

Three transports carry the same encrypted packet.

**WebRTC.** `ovvc-rtc` uses `str0m` 0.25 with its pure-Rust `rust-crypto`
backend. Each remote author gets a sans-IO driver task with one UDP socket per
local IPv4 address. The Opus payload is written as a 20 ms RTP sample, and the
remote media is read back into a `MediaPacket` event for the daemon. Every RTP
payload is sealed before it is written and opened before it becomes an event,
so plaintext is never written or emitted. The lower author id creates the
offer, and the higher side creates its connection but emits nothing until the
offer arrives. A failed peer is reported and removed without stopping the rest
of the call. SDP and ICE values travel in signed control frames. The DTLS
certificate is generated in-process with `rcgen` and a P-256 `p256`/`ecdsa`
signer, so neither aws-lc nor CMake is required. This phase gathers host and
loopback candidates only, rejects a non-empty `ice_servers` or `force_relay` in
`RtcConfig::validate`, and does not gather IPv6 candidates. STUN and TURN are a
follow-up design.

**Custom UDP.** `media.transport = "udp"` uses `ovvc-rtc`'s own packet path.
`ovvc-media::rtp` packetises VP9 into RTP fragments and Opus into single RTP
frames; `ovvc-crypto::StreamSealer` seals each packet with a nonce of SSRC and
an extended counter, so packets authenticate independently and audio and video
have separate counters. Frame metadata (origin author, source, dimensions) is
sealed inside the first video packet. Each media peer gets one UDP socket; its
endpoint is published in a signed `NatCandidate` control frame, both sides
punch with a nonce derived from the call and the author pair, and a failed
punch scans the peer's predicted ports. A star hub forwards both media kinds
with the origin preserved. With `daemon.network.stun_servers` set, the endpoint
is the socket's observed public mapping; without it, the host address is the
candidate and the path works on a LAN only.

**libp2p fallback.** The same `MediaPacket` can travel directly over the libp2p
request-response path. The payload is sealed with the same keyring, so the
transport choice does not change the encryption boundary.

## Star hub mixing

`ovvc-audio::HubMixer` is the media-plane half of a star call. Every member,
including the hub, is a source. Each source offers encoded Opus frames into its
own jitter buffer. On each pump the mixer pops at most one frame from every
source, decodes it once, and uses Opus PLC for a gap.

It then builds two things:

* **Local playback for the hub.** This sums every source except the hub, so the
  hub hears the leaves and never its own microphone.
* **One encoded mix per listener.** This sums every source except that
  listener, so a leaf hears the other leaves and the hub but not itself. Each
  listener needs a separate `OpusEncoder`, because the mixes differ and encoder
  state cannot be shared.

The hub does not feed leaf packets into the mesh audio engine a second time, or
the hub would play every leaf twice. The engine still owns the hub microphone,
mute, deafen and push-to-talk, and its encoded microphone packet is the hub's
own source.

`VoiceAudioStats.peers` reports the mixer's leaf source count on the hub and
the current topology peer count on a leaf, which lets a frontend show the live
star instead of a historical decoder count.

## Failure and recovery

A hub takeover rotates the keyring past the announced epoch, publishes a new
`VoiceKey` and requires a new ciphertext and confirmation before media flows
again. A leaf rejoin rotates and republishes as well. Members that rotated
independently can take a bounded number of remote advances per roster rotation,
so they meet on the highest epoch instead of stopping at an intermediate one. A
received epoch far ahead of an aligned local keyring is treated as stale or
hostile, while a keyring that has not yet aligned may adopt the first
authenticated epoch it sees so a joiner is not locked out.

A media frame for the wrong call, the wrong kind, or over the payload limit is
dropped and counted as a bad packet. A decode error plays a concealed frame
instead of aborting the audio pass. One failing media peer never stops the
others.

## Audio backends and pipelines

`ovvc-audio` joins the transport-free media types to a real codec and a
capture/playback device. The engine talks to an `AudioBackend`, never to a
device API directly.

* **`NullBackend`** drives the synthetic source and null sink from
  `ovvc-media`. It runs the whole encode, packet, jitter and decode path
  without a sound card, and it is what CI and the multi-daemon tests use.
* **`PipeWireBackend`** is compiled only on Linux with the `pipewire` feature.
  It implements the same trait, and because it is not `Send` the service builds
  and drives it inside a dedicated OS thread. `scripts/audio-dev-env.sh` stages
  the development headers under `target/` without root.

The engine configuration fixes 48 kHz, mono, 10, 20 or 40 ms frames and a
positive bitrate. The capture and playback audio graphs are declarative TOML
pipelines with bounded node and input counts, and both are validated before a
call starts. Mute, deafen and push-to-talk are applied on the capture or
playback side without tearing down audio state. The engine also runs the
capture processing the voice settings expose: a noise gate zeroes frames below
the speaking threshold, automatic gain smooths the input toward a target, and
a sparse normalised-LMS echo canceller subtracts the rendered playback from the
captured frame, pausing adaptation on frame-level double talk.

## Limits

* Video is single-layer VP9. An encoder that emits several spatial layers in
  one access unit is not supported. The default Linux and Windows builds carry
  the camera and screen sources; a hardware VP9 encoder is a preference, not a
  requirement, and software `libvpx-vp9` is always the fallback.
* Screen-share audio captures the desktop monitor on Linux only. A build with
  no PulseAudio or PipeWire monitor advertises no `screen-audio` capability and
  keeps the call running without it.
* No live Codec 2 path. `voice-low` ships as narrowband Opus, but the Codec 2
  `voice-minimal` tier has no backend and the configuration rejects it.
* No per-message ratchet. Key confirmation is explicit: media stays refused in
  both directions until the 32-byte `VoiceKeyConfirm` tag verifies (see
  [Encryption and key topology](#encryption-and-key-topology)).
* No STUN or TURN and no IPv6 ICE candidates in this phase. The manager gathers
  IPv4 host and loopback candidates only, and rejects a non-empty `ice_servers`
  or `force_relay` instead of silently falling back.
* No simulcast and no multi-resolution video. The shipped video path is
  single-layer VP9.
* One audio device per daemon. Two clients on one machine share the microphone
  and speaker, so a repeatable call test uses the null backend and separate
  processes.
* Real-hardware capture is unverified. The automated audio tests use the null
  backend, and the video test needs a `v4l2` device; no captured frame or
  recorded call from a physical camera or microphone is part of the evidence.
* A hub is a single point of failure for the duration of a takeover. The
  election promotes a backup and the key epoch rotates, but there is a short
  media gap while the new hub reconnects the leaves.
