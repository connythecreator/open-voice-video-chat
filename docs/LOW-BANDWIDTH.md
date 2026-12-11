# Low-bandwidth mode

Low-bandwidth mode is an opt-in profile that cuts the bytes ovvc puts on the
wire. It is off by default, and a default configuration keeps the same event
signatures, media policy and payload bytes as before.

**Correction: low-bandwidth keeps the same cryptography.** Every event stays
hybrid Ed25519 + ML-DSA-65. The signature downgrade described below is
**withdrawn in the next change**. This tree still contains the
`signatures = "ed25519"` field, but it is no longer a supported low-bandwidth
option and must not be selected; the Ed25519 column in the measured table is a
recorded experiment, not a shipping choice.

```toml
[low_bandwidth]
enabled = true
# Hybrid (Ed25519 + ML-DSA-65) is the only supported signing policy. The
# `signatures = "ed25519"` downgrade still exists in this tree but is
# withdrawn in the next change; do not set it.
signatures = "hybrid"
# At most one typing/presence/read-marker send per this many milliseconds.
coalesce_ms = 1000
# Compress Sync response frames above 512 bytes.
compression = true
```

Or, on a running daemon, `ovvc --low-bandwidth <command>` (`chat`, `guild
join`, `dm`). The flag turns on the transport and media parts at runtime.
Low-bandwidth keeps the default hybrid event signatures; the signing policy is
a configuration-file option that applies when the daemon starts, so a frontend
can never change it either.

`ovvc config validate` prints a warning when the profile is on, and the daemon
prints the same warning at start.

## Measured table

The counter is `ovvc_net::wire_budget`. It uses the real postcard event
encoding, real control-frame signatures and the real transport compressor. The
fixed workload is 200 short chat messages, one minute of call metadata (one
heartbeat per second), 120 typing frames, 60 presence frames and 120 read
markers. Ids, timestamps, nonces and seeds are constants, so the numbers are
deterministic and a change to any encoder moves them.

Run it with:

```sh
cargo test -p ovvc-net --lib wire_budget -- --nocapture
```

| Component | Default (hybrid) | Low bandwidth, hybrid | Low bandwidth, Ed25519 (withdrawn) |
| --- | ---: | ---: | ---: |
| 200 messages | 1,094,434 | 730,070 | 15,012 |
| 1 min call metadata | 10,122 | 10,122 | 10,122 |
| Typing / presence / read markers | 684,960 | 352,790 | 31,137 |
| **Total** | **1,789,516** | **1,092,982** | **56,271** |
| Ratio against default | 1.00x | **1.64x smaller** | **31.80x smaller** |

The default total is pinned in the test (`DEFAULT_TOTAL`), so an accidental
change to the event or control encoding fails the default-equality check even
if the low-bandwidth direction still holds.

Compression alone saves 364,364 bytes on the 200-message page in the hybrid
run. The dominant remaining cost there is the 5,336-byte hybrid signature on
every event: 200 messages × 5,336 B ≈ 1.07 MB, which DEFLATE cannot shrink
because the signature bytes are already high-entropy. That is why the signature
shape looks like the largest lever; low-bandwidth deliberately does **not** pull
it, because dropping ML-DSA-65 would cost post-quantum authenticity.

## The signature policy (downgrade withdrawn)

- **Hybrid is the only supported policy.** Every new event is
  `ed25519 | ml-dsa-65 | ml-dsa-65-verifying-key` = 5,336 bytes, under both the
  default profile and low-bandwidth mode.
- **`signatures = "ed25519"` is withdrawn in the next change.** The field and
  the 64-byte legacy write path still exist in this tree, and the measured table
  above records what the experiment produced, but it is no longer advertised or
  supported as a low-bandwidth option. Do not set it. It wrote the 64-byte
  legacy shape with no post-quantum authenticity claim, and the next change
  removes it.
- **The capability report says which shape is live.** `Op::Capabilities`
  reports `signatures: hybrid-v1` for a supported configuration, and the profile
  adds a `low-bandwidth` feature line.

### The carried post-quantum key was not dropped

A second saving is possible in theory: if the author's ML-DSA-65 key were
already pinned, the `ml-dsa-65-verifying-key` part (1,952 bytes plus framing =
1,955 bytes, 36.6% of the envelope) could be omitted and an event whose key
differed could be refused. That saving is **not implemented**, because there is
no safe place to pin the key today:

- `AuthorId` is only the Ed25519 key. Nothing in the signed roster, invite or
  event envelope carries an author's ML-DSA-65 key.
- The only current source of that key is the event itself. A receiver that has
  never seen the author would have to trust a key supplied out of band, which
  is exactly the substitution the carried key and the hybrid signing domain
  prevent.
- A two-part envelope would also be unreadable by the current verifier, so it
  needs a roster/key-commitment change first.

If that pinning lands, the theoretical saving is 1,955 bytes per event
(≈391 KB over this 200-message workload) without giving up the classical
signature. Until then, hybrid is the only supported option; the explicit
Ed25519 downgrade is withdrawn in the next change.

## Transport compression

- Algorithm: DEFLATE/Zlib through `flate2`'s pure-Rust `miniz_oxide` backend.
  No native codec and no new system dependency.
- Where: the transport frame, never inside a signed body. The receiver
  decompresses the frame and then decodes the ordinary `WireResponse`. Every
  signed event inside is byte-identical and verifies exactly as before.
- When: only when the low-bandwidth profile is on, the inner response is above
  512 bytes, and the compressed frame is actually smaller. A small `Ack` or a
  signature-only page is sent unchanged.
- Bounds: the uncompressed length is carried and checked; a frame that expands
  past 16 MiB, an unknown algorithm, a truncated stream, a checksum failure and
  a nested wrapper are all refused with a diagnostic, not a panic.
- Version: `WireResponse::Compressed` is a new variant, so the guild protocol
  moves to `/ovvc/5`. An `/ovvc/4` peer is refused at negotiation with a
  message naming both versions. This is the price of not sending a frame an old
  peer would misdecode.

## Ephemeral coalescing

Typing, presence and read markers are coalesced per author/key:

- Typing: one key per `(author, channel)`. Presence: one key per `(author)`.
- Read markers: one key per `(author, channel)` on the network send path. The
  store still keeps every locally written marker; only the redundant network
  sends are held.
- Rule: the first value is sent immediately. Values inside the interval replace
  one another, and the newest is sent by the next interval tick or the next
  value after the interval. Identical pending values are dropped.
- Interval: `coalesce_ms`, default 1,000 ms.
- Correctness: the latest value is never lost while the client keeps writing,
  and the periodic resync is the final backstop if a held send is lost. Read
  state converges on the newest `(lamport, event_id)` cursor; intermediate
  markers are not needed to converge and are still in the durable log on the
  sender.
- Not coalesced: voice signalling, media keys, call state, roster snapshots and
  heartbeats. Delaying those would change call correctness, not just the byte
  count.

## Media caps

The profile reuses the existing `ovvc_media::BandwidthProfile` table and
`MediaPolicy::low_bandwidth()` rather than inventing constants:

- Audio ceiling: `voice-low` (Opus narrowband, 6 kbps nominal, 8 kHz sample
  rate). The daemon's effective audio profile is capped at `voice-low`.
- Video and screen sharing: disabled. A join or state update that asks for
  either is refused with the stable errors `video is disabled by the
  low-bandwidth profile` and `screen sharing is disabled by the low-bandwidth
  profile`.
- Push-to-talk stays available. The profile does not force the PTT-only
  `voice-minimal` tier, which this build cannot encode anyway (no Codec 2
  backend).
- Media policy: `MediaPolicy::low_bandwidth()` caps audio at 32 kbps, sets the
  video cap to zero and lists no usable video codec while keeping Opus and
  Codec 2 names for negotiation.

## Trade-offs you accept

1. **No post-quantum authenticity trade-off.** Low-bandwidth keeps the hybrid
   signature. The `signatures = "ed25519"` downgrade that would have traded
   post-quantum authenticity for bytes is withdrawn in the next change and is
   not a supported option.
2. **Audio quality drops to narrowband** (6 kbps Opus) and video/screen sharing
   is unavailable for calls under this profile.
3. **Ephemeral latency**: typing and presence can lag by up to `coalesce_ms`.
4. **Compression CPU** on both ends for large sync pages. Small frames skip it.
5. **New guild protocol (`/ovvc/5`)**: an old `/ovvc/4` peer is refused until
   both ends upgrade.
6. **Signing policy is daemon-start only.** The runtime toggle cannot change how
   events are signed; change the config and restart for that. In this tree the
   only supported value is `hybrid`.
