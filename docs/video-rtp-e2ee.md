# Video RTP and end-to-end encryption

Status: 2026-12-02. The custom packet path is wired end to end. With
`media.transport = "udp"`, each media peer gets a UDP socket, the endpoint is
published as a signed `NatCandidate`, both peers punch, and `ovvc_rtc::udp_media`
carries VP9 frames sealed per packet with per-stream keys. Completed frames are
displayed as the origin author, and the star hub forwards them to the other
leaves. When `network.stun_servers` is configured, the published endpoint is
the media socket's observed public mapping; without it, the host address is the
candidate and the path works on a LAN only. The two-daemon camera test runs
libp2p, WebRTC and UDP, and all four video tests pass. The str0m path remains
for `media.transport = "webrtc"` and still uses the synthetic header below.

## Why video RTP needs a different seal than audio

Audio writes an Opus payload to str0m. Opus is opaque to the payloader, so the
daemon seals the payload end to end first and str0m simply packets the
ciphertext.

VP9 is not opaque to str0m 0.25. Its payloader calls
`detect_vp9_keyframe_bitstream(payload)`, which reads the first byte of the
uncompressed VP9 header to decide whether the sample is a keyframe, and uses
that to set the RTP payload descriptor's `P` and `SS` bits. Sealing the whole
access unit before `Writer::write` would make that byte opaque, the sample
would be treated as an inter-frame, and a late joiner would never decode.

The same is true for VP8 and H.264: every video payloader in str0m inspects the
bitstream.

## Current approach: synthetic header, whole frame sealed

1. The capture service hands the encoder's access unit to the RTC manager.
2. The manager builds a one-byte **synthetic** VP9 header from the frame's
   keyframe flag only:
   - keyframe: `0x82` (`0b10` marker, profile 0, keyframe, show)
   - inter: `0x86` (`0b10` marker, profile 0, inter-frame, show)
3. The manager seals the **entire real access unit** with the call's
   `MediaKeyring`, exactly as audio does.
4. It writes `synthetic_byte || ciphertext` to str0m. The payloader reads the
   synthetic byte and packets the ciphertext unchanged.
5. The receiver reassembles the sample, splits off the synthetic byte, and
   decrypts the rest. The recovered bytes are the original VP9 access unit.

What leaks: one byte of frame type, which the RTP payload descriptor and the
receiver's keyframe handling already need to expose. What does not leak: the
real VP9 uncompressed header, the compressed header, and every pixel byte.

The synthetic byte is not copied from the real header, so it carries no
picture parameters (resolution, profile, colour, tiling). Those travel in a
small control frame beside RTP, sent on keyframes and resolution changes and
retained per `(author, source)`.

## Limits of this approach

- The access unit is sealed as one AEAD frame. A lost RTP packet loses the
  whole frame, which is already true for any complete-frame decoder.
- The seal is per access unit, not per RTP packet, so a middlebox that
  reorders or duplicates RTP packets inside one access unit does not see a
  per-packet nonce. SRTP already covers reordering and replay on the wire.
- A hardware encoder that emits multiple spatial layers in one sample needs
  the synthetic header to describe the layer structure. Single-layer VP9 is
  the supported case now.
- Audio and video share the pairwise cipher's counter sequence per direction.
  RTP carries them on separate streams, so heavy reordering between the two
  could look like a replay to the shared window. The current call tests run
  both together and pass, but per-stream counters are part of the custom
  packetiser work below.

## Custom packetiser, in progress

The packetisation foundation is implemented:

- `ovvc_media::rtp` packetises a single-layer VP9 access unit into a 12-byte
  RTP header plus a one-byte descriptor, with B/E/P bits, MTU fragmentation and
  per-stream sequence state. `RtpDepacketiser` reassembles by SSRC and
  timestamp and tolerates reordering; a missing fragment leaves the assembly
  pending.
- `ovvc_crypto::StreamSealer` seals each packet body with ChaCha20-Poly1305
  under a nonce of SSRC plus an extended 64-bit counter, so two streams never
  share a nonce and a packet authenticates on its own. `PacketReplay` accepts a
  counter only after the tag verifies.
- `crates/ovvc-rtc/tests/rtp_packetiser.rs` carries a sealed multi-packet
  keyframe out of order and recovers it.
- `ovvc_rtc::udp_media` runs one actor per peer over a real UDP socket: it
  packetises and seals outgoing packets, accepts only datagrams from the
  configured remote, extends the wrapping sequence to a 64-bit counter, opens
  each packet and reassembles frames. A loopback test carries a sealed
  multi-packet keyframe between two actors.
- `MediaKeyring::stream_send_key` / `stream_recv_key` derive a per-stream key
  from the pairwise secret, so one member's send key is the peer's receive key.

The candidate also carries the ports `ovvc_nat::predict` computes for the
media socket. If the punch fails, the actor runs a bounded `birthday_scan` on
the peer's predicted ports with the same nonce and adopts the source that
answers, which is the symmetric-NAT path.

Audio now uses the same path when `media.transport = "udp"`: Opus frames have
their own SSRC, sequence counter, replay window and per-stream key, and one
UDP actor per peer carries both media kinds. A two-daemon test proves Opus
crosses with real energy.

Still to do:

- Decide whether the str0m video path (and its synthetic header) is retired or
  kept as a `media.transport = "webrtc"` option.

The design below remains the target. It removes the one-byte leak, gives
per-packet authentication, and lets the receiver start decoding from any
keyframe without a side channel.

- Packetise the real VP9 access unit first, including keyframe and layer bits.
- Seal **each RTP packet body** with the call keyring, using a nonce derived
  from the SSRC and RTP sequence number, so a lost or reordered packet is
  independent and the receiver can authenticate out of order.
- Carry the AEAD tag in the RTP payload suffix or a header extension, and keep
  the RTP header readable for jitter buffering, feedback and congestion
  control.
- Negotiate the codec and the encryption scheme together, so a peer without
  the key never receives picture data and never has to trust a synthetic
  header.
- Keep the header-extension metadata (width, height, keyframe) authenticated
  with the packet, replacing the separate control frame.

That design removes the one-byte leak, gives per-packet authentication, and
lets the receiver start decoding from any keyframe without a side channel. It
should be done with the custom packetiser, not bolted onto str0m.
