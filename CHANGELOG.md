# Changelog

All notable changes to ovvc are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). The project is pre-1.0, so a minor
version may change a wire format and refuse an older peer at the boundary.

## [0.1.0] - Unreleased

The first coherent release line. No tag or published artifact exists yet.

### Added

* A signed, append-only event log with Ed25519 identity, canonical postcard
  encoding, Lamport clocks, author sequence and previous-event links (imports
  are shape-checked and linked to the author's head; local writes still bypass
  `validate_import`, see Known limits), and verify-before-index storage.
* The redb storage backend with per-guild append-only segment files, torn-tail
  recovery and a `(lamport, event_id)` sync cursor.
* Communes, categories, text and voice channels, messages, replies, mentions,
  edits, deletes, reactions, read markers and search.
* Content-addressed attachments up to 25 MiB, with per-message metadata and a
  bounded blob fetch path.
* Member display names, profiles, presence, typing indicators and direct
  messages.
* libp2p networking with TCP, Noise, Yamux, request-response sync, mDNS,
  Kademlia, relay, DCUtR, UPnP and NAT-PMP, plus address ranking, deduplication
  and connection limits.
* Event forwarding after import, sync retry with backoff and a periodic resync.
* A signed ephemeral control plane for presence, typing, voice membership,
  WebRTC signalling, voice keys and the media election.
* A lease-based master/backup election with positive-liveness promotion, a
  health window, capacity sampling and deterministic ranking.
* End-to-end encrypted voice with per-call X-Wing hybrid key agreement
  (X25519 plus ML-KEM-768), explicit key confirmation, ChaCha20-Poly1305,
  per-direction counters, a replay window and key epochs.
* Control protocol 11, media key schedule 2 and IPC 11.0/27 for the hybrid
  handshake frames and the `pq-hybrid` capability, with the hybrid schedule
  and confirmation state reported in `VoiceAudioStats`.
* A direct pair for two members, a mesh up to six members, and a flat star
  above that with leaf-to-hub keys and per-listener re-sealing.
* A star hub audio mixer that decodes each leaf once, mixes a separate downlink
  per listener and excludes the listener and the hub microphone.
* Opus 48 kHz mono encoding, one decoder per peer, jitter buffering, Opus loss
  concealment, level detection and push-to-talk, mute and deafen.
* Adaptive Opus voice profiles: `voice-standard` (48 kHz encoder, up to
  fullband, 10 kbps) and `voice-low` (narrowband at 6 kbps), chosen per sender
  from signed receiver loss reports, with the star hub choosing a profile for
  each listener.
* A signed `VoiceQuality` control frame, the live source profile in
  `VoiceHeartbeat`, and `profile`, `allowed_profiles` and `downlink_profile`
  in `VoiceAudioStats`.
* `voice-minimal` is a configuration error that names the missing Codec 2
  backend rather than silently encoding the wrong tier.
* WebRTC audio through `webrtc-rs` and a libp2p media fallback, both carrying
  the same encrypted packet.
* A null audio backend for CI and multi-daemon tests, and a PipeWire backend
  behind the `pipewire` feature.
* The `ovvc-daemon` process, its Unix socket IPC protocol, uid check, discovery
  record, single-writer store ownership and runtime capability report.
* The `ovvc` CLI, `ovvc-tui` terminal client and `ovvc-gui` egui client.
* Layered configuration with system and user files, system drop-ins, named
  profiles, environment variables and flags.
* Shared themes and a `theme.toml` palette.
* The optional `ovvc-server` libp2p relay.
* Per-guild redb index sharding (`d7d7d41`, merged `3a8fc2e`): `index.redb` is
  a meta shard, each commune's tables live in `shards/<guild_hex>.redb`, and
  attachment bytes live in 16 `blobs/<nn>.redb` buckets. The global
  `EVENTS_BY_ID` directory stores a 48-byte `EventRef` (guild id plus log
  location). The event logs stay canonical, and the guild and meta redb files
  are indexes over them; the blob shards are primary storage.
* An opt-in IRCv3 gateway, `ovvc-irc` (`1c01c32`, merged `e62dcab`), a frontend
  over `ovvc-remote` that never writes a new event kind. It terminates TLS
  (`b9baa0f`, merged `2c7ad78`) and requires TLS plus SASL for a non-loopback
  bind; the typing indicator is not implemented.
* The membership roster foundation (`39524e2`, merged `dfaa3af`):
  `MEMBER_HISTORY`, `author_was_member_at(guild, author, (lamport, event_id))`
  and a founder-signed `RosterAdopted` marker (reserved tag 20 `Unknown`). It
  records the admitted set but does not enforce admission.
* Ember, Ash, Void and Moss terminal themes (`7496b6a`, merged `30353f2`) and
  persisted text scale, increased contrast and density preferences (`ac3daa3`,
  merged `5224839`).
* AccessKit over AT-SPI plus button roles and names for custom-painted controls
  (`0e0daa6`, `66238d5`), and density, focus rings and narrow reflow across the
  dense rows (`77d748b`, merged `8b7aa2b`) with the settings tab/hint overlap
  fixed at narrow widths (`ce527de`, merged `f1fb6fc`).
* GUI motion with a reduced-motion path and persisted animation levels
  (`a9d31e1`, `5d76ffd`).
* Fuzz targets for announcements, invites, events, media packets, audio
  decode, the audio loopback and the GUI.
* Documentation for the architecture, the protocol, the media plane and the
  public roadmap.

### Changed

* Version 2 events use a tagged event kind, so an unknown kind is preserved and
  ignored instead of making the log undecodable. Version 1 events remain
  readable.
* The control protocol is version 11 and the local IPC protocol is 11.0 with
  flat counter 27. The policy format is version 2 and the configuration
  format is version 2.
* The WebRTC audio bitrate floor is 6 kbps, so SDP advertises the low tier
  while the adaptive profile stays under the ceiling.
* The flat star replaced the earlier tree-shaped forwarding topology, so the
  leaf-to-hub key rule can key it directly.
* Address policy is source-aware (`324fc59`, merged `31e47d5`): configured
  `dial`/relay targets stay trusted, RFC1918 and IPv6 ULA peers are allowed,
  untrusted DNS names are refused, and own-host targets are denied from
  untrusted sources unless `OVVC_NET_ALLOW_LOCAL` is set. Link-local is still
  filtered by the multiaddr usability check.
* The daemon hardens its boundaries (`04640c9`, merged `4ca9c71`): control
  frames on an unknown session are rejected before the hub, idle sessions
  expire, the hub caps at `MAX_SESSIONS = 4096`, history is clamped to
  `MAX_PAGE = 500`, remote calls time out at 30 s (120 s for blobs), each IPC
  connection runs at most 8 requests at once, the socket is temp-bound,
  chmod `0600` and renamed, and non-Linux Unix refuses to start without a
  peer-credential check.

### Fixed

* Version 1 invites could forge the founder pin (`f3b41e9`, merged `4bc46be`):
  `verify` exempted version 1 from `host == founder` and the v1 signature
  covered no founder, so a re-encoded body could pin an attacker. Every
  version now requires `host == founder`, and `decode` normalises a canonical
  v1 body to `founder = host`.
* The two sharding data-loss bugs are closed (`39524e2`, merged `dfaa3af`). A
  deleted `shards/<guild_hex>.redb` is rebuilt from its log: the proof run
  restored 4006 events, 2 members and 2 channels in 408 ms. A legacy
  `index.redb` migration copies `BLOBS` into the blob shards, so an attachment
  stored before the upgrade is readable afterwards; `index.legacy.redb` is kept
  until an operator verifies the copy. The stale `META_SOURCE` claim on prune is
  fixed too.
* Store recovery and admission hardened (`39524e2`): imported events must
  extend the author's head or are refused with a recorded `PrevConflict`; a
  replayed event is a duplicate; `EventKind::Unknown` is capped at the 16 KiB
  message body; an author is capped at 200,000 events with the stable `author
  log budget exhausted` error; records carry CRC32C with torn-tail truncation
  and interior-corruption errors; and a durable recovery cursor resumes a
  reopen (2.0 ms versus 454-596 ms for a full 4006-event replay).
* Net hardening (`cb917ff`, merged `7f3eca0`): `Blob` is charged to the request
  governor and read once per transfer through a 2-entry cache; an in-flight slot
  is released right after the store work and the drain skips a capped peer
  instead of blocking FIFO; `Media` requires a proven guild author and is
  governed; a sync page is not forwarded per event (periodic resync covers the
  other peers) and a forwarded `Deliver` is capped at 8 in flight per peer; a
  process-wide and per-remote-IP bucket sit in front of the per-peer bucket;
  and the founder pin survives resume/repair and is read from the stored guild.

### Security

* Canonical postcard decoding at every trust boundary rejects trailing bytes
  and overlong varints.
* Event validation covers the version, guild and channel relationship,
  per-kind structure, size caps, Lamport range, the sequence/predecessor shape
  and the author-head link, and timestamp skew before indexing. Local writes
  still bypass `validate_import` (see Known limits).
* Invite version 2 signs a `founder` pin and both mint and verify require
  `host == founder` (`91c9938`, merged `cb6047a`), so a member cannot mint an
  authoritative-looking code for a commune they do not own. Version 1 codes
  still decode with the signed host as the pin; a v1 code cannot carry a
  delegated admin because its signature does not cover `founder`.
* Inbound `Sync`/`Deliver` is bounded by a per-peer token bucket (burst 32,
  refill 16/s) and at most 4 in-flight requests per peer and 16 globally, with
  a 64-entry deferred queue (8 per peer) that drops a request at 30 s
  (`91c9938`, merged `cb6047a`).
* Control frames are signed, bounded, timestamped and nonce-tagged, with a
  replay guard and a rate limiter.
* The local socket checks the peer's OS uid before accepting a frontend.
* Display names and message bodies are sanitised before they reach a terminal
  or a log line.
* Media is sealed before it is written or emitted, and a peer key is installed
  only after its signed control frame is verified.

### Known limits

* Video and screen sharing use VP9 over the encrypted media path. Real-hardware
  capture is unverified, and the source picker is unbacked-ui.
* Plugins have no loader or sandbox, and the frontends hide the controls.
* Relay-only mode and hiding your IP are not implemented, and the frontends
  hide the controls.
* Channel deletion is not implemented, and the frontends hide the control.
  Avatar picking ships in the GUI and setup wizard.
* Guild policy is a read model and is not enforced.
* The local index is sharded by commune, and a deleted guild shard rebuilds
  from its log. Every member still replicates the full event log, though: there
  is no erasure coding, no history split across peers, the blob bucket count is
  fixed at 16, and `EVENTS_BY_ID` remains one global table. `index.legacy.redb`
  is kept until an operator verifies the migrated blobs.
* `seq`/`prev` is enforced for imported events (shape plus author-head linkage,
  with a recorded `PrevConflict`), but local writes still go through
  `append_new_event`, which does not run `validate_import`; the write path
  depends on membership/roles work to reach the shared gate.
* The roster is recorded (`MEMBER_HISTORY`, `RosterAdopted`) but not enforced:
  a guild id alone still reads and writes the log until membership-auth Stage 2.
  Sync imports also still commit per event, so a large join is slow.
* Invite version 3 (`founder`, `invite_id`, `single_use`, `invitee`) is in
  flight on the membership-auth lane and is not shipped in this tree; v2 stays
  the current shape and v1/v2 still decode.
* A slow frontend loses events silently: the daemon and `ovvc-remote` both
  continue on `Lagged`, so there is no reload-from-storage notification yet
  (`lag-resync` unmerged).
* The IRC gateway terminates TLS and fails closed on a non-loopback bind
  without a certificate, a key and a token file (`b9baa0f`); a real
  non-loopback bind is not yet exercised. `+typing` is a NOTICE because
  `ovvc-remote` has no `set_typing`.
* Media keys rotate per epoch, not per message; key confirmation is explicit.
* Windows and WSL parity are not part of this release line.
* Linux is the supported platform.
* Static musl is proven manually for the four headless binaries (`fd1d2db`);
  the GUI is a dynamic musl companion and there is no CI musl job. Packaging
  files exist, but no packaged or signed release has been built or published.
* A physical three-machine star, a distro first-run matrix and real-hardware
  audio/video capture are unverified.
