# Per-sender adaptive voice profiles

Date: 2026-12-03
Status: approved 2026-12-03

## Intent

A call on a weak link should not fail because it is fixed at 48 kHz Opus. Each
member should be able to encode its own outgoing audio at a lower voice
profile when its receivers report loss, without forcing every other member down
with it. The same rule should apply to the hub's per-listener downlink in a star
call, so one weak leaf gets a low-profile mix and the other leaves keep the
standard one.

This is the first slice of the media set in `docs/ROADMAP.md`: lower voice
profiles and Codec 2, IPv6 ICE, a cheaper stats path, hub-change recovery, and
media key confirmation with a ratchet. It implements the Opus tiers only.
Codec 2 is deliberately left to its own slice because `voice-minimal` is
push-to-talk only, uses a 40 ms frame, and the pure-Rust Codec 2 crate is
LGPL-2.1-only AND MIT, which is a distribution decision for the project owner.

## Goals

* Ship the existing `voice-low` tier as a real Opus encoder mode: narrowband,
  6 kbps, 20 ms frames.
* Choose the profile per sender, from receiver quality reports, with hysteresis
  and a dwell time so the choice does not oscillate.
* Apply the same per-sender rule to the hub's per-listener downlink encoders.
* Keep every decoder at the configured 48 kHz API rate and keep the capture and
  playback graph at 48 kHz, so no resampler is added.
* Report the current profile to the frontends, and show it in the expert detail
  level.
* Keep the change testable with the null audio backend and the existing
  two-daemon and star test harnesses.

## Non-goals

* Codec 2, `voice-minimal`, push-to-talk-only calls and 40 ms frames.
* Changing the call topology or the hub election.
* IPv6 ICE, STUN or TURN.
* A new stats transport or a cheaper per-peer stats collection path.
* Media key confirmation or a per-message ratchet.
* Changing the video path or the VP9 profile.

## Anti-goals

* A call whose audio changes profile every few seconds.
* A receiver that needs a new decoder or a different frame size when a sender
  changes profile.
* A weak leaf that degrades the audio of every other leaf in a star call.
* A silent fallback that reports a profile the daemon cannot encode.

## What exists today

`ovvc-media::VoiceProfile` already names three tiers: `Standard` (Opus, 48 kHz,
10 kbps, 20 ms), `Low` (Opus, 8 kHz, 6 kbps, 20 ms) and `Minimal` (Codec 2,
8 kHz, 2 kbps, 40 ms, push-to-talk only). `ProfileSet` carries a member's
supported tiers, `VoiceJoin` carries it, and `VoiceMember` stores it.
`ovvc_media::codec::negotiate` intersects the sets and returns the best common
profile.

The rest of the path does not use the result. `engine_config` in the daemon
maps the configured profile to a bitrate only, so `voice-low` still runs at
48 kHz, and a negotiated `codec2` profile is stored in the call but never
applied. `ovvc-audio::OpusEncoder` and `OpusDecoder` hardcode 48 kHz. The hub
mixer builds one decoder per source and one encoder per listener from the same
`EngineConfig`, so every stream in a star shares one profile.

The daemon advertises `ProfileSet::ALL` in `VoiceJoin`, including the Codec 2
tier it cannot encode, and the runtime capability report lists only `opus`.
The decoder already resamples internally, because `opus-pure` has a SILK
resampler and a CELT downsample path, so a 48 kHz decoder can decode a
narrowband packet and return 48 kHz samples.

## Approaches considered

1. **Fixed profile at call start.** Implement 8 kHz Opus and honour the
   negotiated profile once. Smallest change, but a call never falls back, so it
   does not match the roadmap sentence.
2. **Call-wide adaptive fallback.** One profile for the whole call, moved down
   when any member's link degrades. Simple, but it punishes every member for
   one weak link and the hub mixer still has one configuration.
3. **Per-sender adaptive fallback.** Each sender chooses its own profile from
   reports about its own outgoing streams, and the hub chooses one profile per
   listener for its downlink mixes. Keeps quality for strong members and is the
   only option that matches the roadmap sentence for a star call.

Option 3 is the chosen approach. Options 1 and 2 are recorded here and not
implemented.

## Design

### Profile semantics

The Opus tiers keep the existing 20 ms frame. `Standard` is 48 kHz fullband at
10 kbps. `Low` is narrowband at 6 kbps, still encoded from the 48 kHz capture
buffer and still returned by a 48 kHz decoder. The `Low` encoder sets the
bitrate to 6 kbps and caps the bandwidth at narrowband, so the packet header,
the frame duration and the decoder output rate stay valid for every receiver.
There is no resampling stage and no decoder reconfiguration.

`Minimal` stays in the type table and the parser, but it is removed from the
advertised `ProfileSet` and from the call's allowed set until a Codec 2 backend
exists. The runtime capability report keeps `audio_codecs = ["opus"]`.

### Allowed set and current profile

A member's allowed set is the intersection of every call member's
`ProfileSet`, the local configuration's ceiling, and the profiles the local
build can encode. The intersection is recomputed when the roster changes.
`negotiate` continues to return the best common profile and is used as the
initial choice. Each sender may then choose any profile in the allowed set.

The configuration's `audio.profile` becomes a ceiling. `voice-low` means the
member never sends `standard`, and `voice-standard` means it may use either
Opus tier.

### Quality reports

A new signed control frame carries a receiver's view of the senders it hears:

```text
VoiceQuality {
  channel_id: ChannelId,
  window_ms: u16,                 // 1000..10000
  reports: Vec<PeerQuality>,      // bounded by the call member limit
}

PeerQuality {
  sender: AuthorId,
  loss_permille: u16,             // 0..1000
  received: u32,
  expected: u32,
}
```

The receiver computes `received` and `expected` from a per-sender sliding
window over the media sequence numbers, in `ovvc-media`, so the rule is the
same for WebRTC, custom UDP and libp2p. The window extends the 16-bit sequence
to 32 bits and treats a late or reordered packet as received, so reordering
does not look like loss. The window is the last 100 sequence numbers, about two
seconds at the 20 ms frame period. `expected` is the number of sequence numbers
in that span, `received` is the number marked present, and `loss_permille` is
derived from the two. The window needs no arrival clock. A jump of more than
100 sequences, which is a silence longer than the window, starts a fresh
window, and a packet older than the window is counted as late and ignored.

A receiver that is deafened sends no reports, because it is not decoding and
its view would be wrong. Undeafening resets its windows. A sender with
`expected == 0`, because it is muted, idle on push-to-talk or has not been
heard in the window, is omitted from `reports`. A sender with no fresh report
keeps its current profile. A report is sent once every two seconds per call,
is rate limited like every other control frame, is clamped to the field
ranges, and is rejected when it names an author outside the call roster.

The frame is appended at the end of `ControlKind` and `CONTROL_VERSION` moves
from 9 to 10. The existing rule still applies: a call between different control
versions is refused at the frame check, so this slice does not claim mixed
version calls.

### Selection rule

`ovvc-media` gains a transport-free `VoiceProfileController`. It owns no
sockets and no codecs. It takes the allowed set, the configured ceiling and the
reports about the local sender, and returns the profile the encoder should use.

* Start at the highest allowed profile.
* Move down when the worst report has loss at or above 5%, sustained for 3
  seconds.
* Move up when the worst report has loss at or below 1%, sustained for 10
  seconds.
* Ignore reports older than 10 seconds.
* Never move outside the allowed set and never change more than once every 5
  seconds.
* A sender with no reports stays at its current profile. A new call starts at
  the negotiated profile.

The worst report is the one with the highest loss. The controller is
deterministic and time is passed in, so the thresholds are unit tests.

### Engine and mixer

`OpusEncoder` gains a `profile` and a `set_profile` method. The method changes
the bitrate and the bandwidth cap in place, without recreating the encoder and
without changing the 20 ms frame or the 48 kHz sample count. `EngineConfig`
gains the allowed ceiling, and the engine applies the controller's choice to
its microphone encoder.

Each engine also owns a `ReceiveQuality` window per remote author, fed from the
media sequence in `AudioEngine::receive`. The window is what the receiver sends
in `VoiceQuality`, and it needs no arrival clock and no transport stats. The
newest samples travel out in `AudioStats` once a second, and the daemon builds
the control frame from them. A deafened engine skips the window because
`receive` returns before it, and undeafening resets the windows.

The hub mixer owns the same window for the leaf packets it receives, because a
hub never hands leaf audio to its own engine. It exposes the samples for the
daemon's quality frame.

The hub mixer keeps one decoder per source at 48 kHz and one encoder per
listener. A source's profile only affects how it was encoded, and the
self-describing Opus packet tells the decoder what to do. In a star call the
hub microphone is a local source for the mixer, not a network stream to the
leaves, so its encoder stays at the highest allowed profile. Each listener's
downlink encoder runs its own controller over that listener's reports about the
hub's downlink, and calls `set_profile` on that listener's encoder. In a mesh
call there is no mixer, and every sender follows the worst report about its own
stream. The hub's local playback stays 48 kHz and is not re-encoded.

`VoiceHeartbeat` gains the sender's current profile, so every member can show
the source profile of every other member without another frame. The received
profile of a stream is read locally from the Opus TOC byte, which names the
bandwidth, so a leaf sees the hub's per-listener choice even though the hub's
heartbeat describes its microphone source. The media plane still decodes solely
from the packet.

### Frontends and IPC

`VoiceAudioStats` gains the local sender's current profile, the allowed set and
`downlink_profile`, which is read from the TOC of the last decoded mix. In a
mesh call the downlink profile equals the sender's source profile. In a star
call it is the hub's per-listener choice, which is the value the weak leaf
needs to see. The existing once-per-second sample already carries the transport
and audio counters, so no new IPC request is needed. The GUI shows the local
profile and the downlink profile in the expert connection block and the voice
panel, and the TUI shows both in the voice view. Simple and advanced detail
keep the current wording. The runtime capability report keeps
`audio_codecs = ["opus"]` and adds `voice_low = true` as a feature flag, so a
frontend can name the tier without assuming it.

### Configuration

`audio.profile` becomes the ceiling for the local sender. `voice-standard`
allows both Opus tiers, and `voice-low` allows only the low tier. A
`voice-minimal` value is rejected by `AudioConfig::validate` with an error that
names the missing Codec 2 backend, because this build cannot encode it and a
silent clamp would hide that. The name stays in the parser so an older or
hand-written file is reported as a clear error, not as an unknown value.

The daemon advertises `ProfileSet` `Standard | Low` in `VoiceJoin` instead of
`ALL`. The call's allowed set is the intersection of the advertised sets and
the local ceiling, so a roster that offers only `Minimal` still fails with
`NoCommonCodec` as it does today.

### RTC bitrate

`MIN_BITRATE_KBPS` in `ovvc-rtc` drops from 8 to 6 so a `voice-low` ceiling can
start WebRTC media. `start_rtc` advertises the ceiling profile's bitrate, not
the controller's current profile, because SDP is not renegotiated on every
switch and the encoder may use less than the maximum. A Standard ceiling
advertises 10 kbps and the encoder may fall to 6, a Low ceiling advertises 6
and never rises. The custom UDP and libp2p paths ignore the field and use the
encoder directly.

## Tests

* `VoiceProfileController` unit tests: every threshold, hysteresis, dwell,
  stale reports, empty reports, ceiling and allowed-set clamping.
* `ReceiveQuality` unit tests: in-order delivery, reordering, a sequence wrap,
  a silence longer than the window, and a deafened receiver producing no
  reports.
* Opus codec test: encode a known tone at `Low`, decode it with a 48 kHz
  decoder, assert 960 samples, non-silent RMS, and a packet whose TOC reports
  narrowband.
* TOC test: a narrowband packet maps to `Low` and a fullband packet maps to
  `Standard`, so `downlink_profile` is not guessed.
* Control frame tests: `VoiceQuality` validation for bounds, roster membership,
  window, and the version bump.
* Config test: `voice-minimal` is rejected with the Codec 2 message, and
  `voice-low` is accepted as a ceiling.
* RTC config test: a 6 kbps `RtcConfig` validates, and a `voice-low` ceiling
  starts WebRTC media.
* Hub mixer test: two listeners, one reports high loss, assert only that
  listener's encoder moves to `Low` and the other stays at `Standard`.
* Null-backend call test: two daemons, inject a loss report, assert the sender
  switches down and the receiver still decodes audio with no new decoder.
* Existing two-daemon, star and video e2e suites stay green.

## Risks

* The Opus narrowband claim at a 48 kHz API rate must be proven by the TOC byte
  test, not assumed from the library documentation.
* The control version bump refuses calls between different versions. The
  project already accepts this for a wire change, and the changelog and
  `docs/PROTOCOL.md` will name it.
* Switching bandwidth in place can produce a short artefact. The 5 second dwell
  keeps changes rare, and the encoder state is not reset.
* `voice-minimal` was accepted by configuration validation before. A config
  that names it will now fail at startup with an explicit Codec 2 message, and
  the changelog will name the change.
* A report flood is bounded by the existing frame size and rate limits, and the
  list of senders is bounded by the call member limit.

## Calls made during the builder check

These were open questions in the first draft. They are settled here as
engineering calls, not as decisions the project owner has already approved.

* **Loss only, no jitter.** The report carries loss and packet counts from a
  sequence window. Jitter would need an arrival clock in the receive path, and
  the existing transport stats do not expose it uniformly, so it is left out.
  Loss is enough to distinguish a weak link.
* **One quality path for all three transports.** The window lives in
  `ovvc-media` and reads the media sequence, so WebRTC, custom UDP and libp2p
  behave the same and no `RtcPeerStats` extension is needed.
* **Deafened and silent senders.** A deafened receiver sends no reports and
  resets on undeafen. A sender with `expected == 0` is omitted, so a mute or an
  idle push-to-talk key cannot force a downgrade.
* **The star hub microphone does not adapt.** It feeds the mixer locally, and
  each listener's downlink encoder is the stream that reaches the leaf.
  Adapting the source as well would narrow every listener's mix for one weak
  leaf.
* **The downlink profile is read from the TOC.** The heartbeat names each
  member's source profile, and the receiver derives the downlink profile from
  the packet it actually decodes, which is the value a weak leaf needs.
* **`voice-minimal` is a hard configuration error.** A silent clamp to
  `voice-low` would violate the anti-goal about reporting a profile the build
  cannot encode.
* **The RTC floor drops to 6 kbps.** The SDP advertises the ceiling, not the
  current adaptive profile, because SDP is not renegotiated on a switch.

## Out of scope and next

Codec 2 needs a separate licensing decision and its own 8 kHz, 40 ms,
push-to-talk path. After this slice the remaining media set is media key
confirmation and a ratchet, IPv6 ICE candidates, cheaper per-peer stats, and
hub-change recovery. Each gets its own design.
