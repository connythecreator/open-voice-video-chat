# Changelog

All notable changes to ovvc are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). The project is pre-1.0, so a minor
version may change a wire format and refuse an older peer at the boundary.

## [Unreleased]

### Added

* **Master and per-user volume.** A call now honours a persisted
  `audio.output_volume_percent` (0–200%, default 100) on every mixed frame, and
  right-clicking a member in the roster sets that member's own gain (0–200%)
  in the mix. The wire version now tracks the build: `IPC_PROTOCOL` is `0.5`
  and `IPC_VERSION` is `5`, appending `Op::SetOutputVolume` and
  `Op::SetUserVolume` behind the existing `voice-audio` capability, and
  fencing every 11.x peer at the handshake.
* **Mic test.** While in a call, the voice settings loop the microphone back
  through the speaker; the network path stays silent and remote playback is
  suppressed for the duration, so the user hears only their own mic.
* **Voice input modes and sensitivity.** The microphone can send every frame
  (`open`), only while F8 is held (`ptt`), or only while the speaking detector
  hears voice (`voice`). Sensitivity moves the voice-activity threshold, and
  the settings are stored in `voice-input.json` so a restart keeps them.
  `Op::GetVoiceInput` and `Op::SetVoiceInput` are appended behind the new
  `voice-input` capability.
* **Capture processing.** The engine can zero frames below the voice-activity
  threshold (noise gate) and smooth a gain toward a target level (automatic
  gain). Both are real per-frame processing with no steady-state allocation,
  and both are switches in the voice settings.
* **Streamer mode.** A privacy switch hides invite addresses, invite codes and
  the local author id while the window is shared, persists the choice beside
  the other presentation preferences, and marks the top bar while it is on.
* **Camera tuning.** The camera settings ask the driver for an even width,
  height and frame rate (480p/720p/1080p at 15/30/60 fps). V4L2 applies the
  format and interval; Media Foundation requests the media type. Both report
  the mode the driver actually chose, and a change restarts only the camera
  capture.
* **Echo cancellation.** A sparse normalised-LMS filter subtracts the speaker
  echo from the captured frame before Opus, using the rendered playback as its
  reference. Adaptation pauses on frame-level double talk. It is a real filter,
  not a toggle that only changes a setting.
* **Hardware encoder selection.** Video options gained a hardware-acceleration
  switch. The daemon tries a VP9 VAAPI or QSV encoder first and falls back to
  software `libvpx-vp9`; `Op::GetVideoStatus` reports the encoder and mode that
  actually ran.
* **Screen-share audio.** While sharing the screen, the daemon can open the
  default sink's PulseAudio/PipeWire monitor, decode it to 48 kHz mono and sum
  it into the outgoing opus stream. The `screen-audio` capability is advertised
  only where the path exists, and a missing monitor fails without stopping the
  call.
* **Persisted video options.** Camera, screen, encoder and share-audio choices
  now live in `video-options.json`, seeded from `[video]` on first start.
* **Push-to-mute.** F9 silences the microphone while held. It is local device
  state, never the published mute flag, and releasing it restores the active
  input mode. The key can be switched off in voice settings.
* **Bitrate ceiling.** A video cap of auto, 1, 2 or 4 Mbps passes `-b:v`,
  `-maxrate` and a two-second `-bufsize` to the encoder; auto keeps the
  constant-quality path.
* **Priority speaker.** While the local detector hears voice, remote playback
  is ducked to 35% with a short release, so the local talker is easier to hear.
* **Fullscreen share.** A shared screen opens over the whole window, with an
  exit control and Escape. The viewer picks the local share first, then any
  member currently sharing.

### Changed

* **Speaking indicator.** The call stage marks the active speaker with a
  vertical spectrum drawn from the base of the participant card instead of the
  `[spk]` text marker and a solid green tile fill. The bars scale with the
  call's level and are clipped to the card.
* **Type scale, contrast and spacing.** Body and description text now never
  falls below 12 px, setting labels are 14 px, section headers are 12 px bold
  accent, descriptions use the muted colour instead of the faint one, and the
  settings gutter and label-to-description gaps sit on the 8 px grid. The
  OpenPencil source, `ovvc-design/UI-RULES.md` and the GUI read the same rules.
* **Dependency and repository hygiene.** The public repository now runs the
  branch, review and security automation described in
  [`docs/BRANCHING.md`](docs/BRANCHING.md), with protected `main`, semantic
  pull-request titles, CodeQL, dependency review, a RustSec audit, OpenSSF
  Scorecard, Dependabot and issue forms. `postcard` no longer enables its
  `heapless` backend, the IRC gateway loads TLS material through
  `rustls-pki-types`, and the upstream advisories accepted for this line are
  recorded in `.cargo/audit.toml`.

## [0.5.0-alpha.1] - 2026-12-12

The first tester drop for the v0.1 feature line. This is an alpha:
design-review controls and planned-only settings sections are compiled out of a
default build, and the interface copy is user-facing rather than
developer-facing. Linux is the supported platform; Windows now compiles a
native WASAPI audio backend but its runtime is still unproven end to end. The
unproven paths below still apply.

### Added

* **Platform-native media backends.** A plain `cargo build` now compiles the
  backend the running target needs, without a feature flag: V4L2 camera capture
  and the runtime-loaded ALSA audio backend on Linux, and WASAPI capture and
  playback on Windows. PipeWire audio stays opt-in with `--features pipewire`,
  so a default Linux build needs no PipeWire development headers and a binary
  starts on a machine without PipeWire installed.
* **Windows WASAPI audio backend.** `ovvc-audio` compiles a WASAPI capture and
  playback backend through `cpal` on Windows. It opens the system default
  endpoints unless a device is configured, requests 48 kHz mono 16-bit audio,
  enumerates devices with friendly endpoint names, and falls back to the null
  backend when no device or no 48 kHz format is available. The audio pickers
  show the friendly name and keep the stable device id as the stored key and a
  tooltip.
* **Windows Media Foundation camera backend.** `ovvc-video` compiles a Media
  Foundation webcam source on Windows. A capture thread owns the source reader,
  requests packed RGB32 at 640x480/30 with a native-geometry fallback, converts
  BGRX rows (including bottom-up strides) to the crate's RGBA layout, and feeds
  the same video pipeline as the Linux V4L2 source. No feature flag is needed:
  the backend is part of every Windows build.
* **Native Windows screen capture.** The Windows screen source now uses GDI
  `BitBlt` on the virtual desktop instead of requiring an `ffmpeg.exe`. It
  preserves the source aspect with a box-filter downscale, honors the frame
  rate and the bounded drop policy, and exposes the same `ScreenStopper` as the
  other sources. `OVVC_SCREEN_CAPTURE=ffmpeg` keeps the FFmpeg `gdigrab` path.
  The VP9 encoder still prefers FFmpeg; the pure-Rust AV1 encoder remains the
  fallback.
* **Local commune delete** (`Op::DeleteGuild`, IPC 11.11/38). A member can
  leave and remove this device's copy of a commune, including its event log,
  index shard, metadata and event-id directory entries. Other members keep
  their copies; this is not a signed delete-for-everyone. The GUI control is
  gated by the daemon-only `commune-delete` capability, and `ovvc
  delete-commune <guild>` (alias `forget`) is the explicit CLI path. Direct
  conversations are refused; the DM list owns those.
* **One multi-call binary** (`ovvc`). The window, terminal client, daemon, CLI
  and IRC gateway now live in one executable that picks a component from
  `argv[0]` or its first word. `cargo run` at the root still opens the window,
  and the installed `ovvc-gui`, `ovvc-daemon`, `ovvc-tui`, `ovvc-irc` and
  `ovvc-cli` names are symlinks to it, so scripts, units and desktop entries
  keep working. A headless build
  (`-p ovvc --no-default-features --features cli,daemon,tui,irc`) drops the
  graphics stack. Frontends still start the daemon as a separate process, so
  the store keeps one writer and the sandbox boundary is unchanged.

* **Host firewall awareness** (`95154ee`, merged `159e1b0`). `ovvc firewall
  check [--port N] [--json]` inspects ufw, firewalld, nftables and iptables
  read-only, prints the exact allow command, and exits `1` only for `Blocked`.
  `ovvc doctor` carries the same summary line, and the daemon logs one warning
  at startup when a concrete listen port looks `Blocked` or `Unknown`. The
  program never opens a firewall, never asks for root and never changes a rule.
  See `docs/FIREWALLS.md`.
* **Erasure-coding library** (`be3e2f9`, merged `5e56fc4`). The new
  `ovvc-erasure` crate implements Reed-Solomon k-of-n shard coding, a
  deterministic per-batch mask over the input (so a shard from another batch
  has different bytes and is refused), BLAKE3 per-shard hashes bound to the
  batch identity and index, and a Merkle shard manifest with a 16 MiB batch cap
  and deterministic output. It is a standalone library: it does **not** assign
  shards, sign the manifest, store shards or touch the network, and it is
  **not wired into the store**. No erasure-coded storage ships.
* **Five fuzz targets** (`2e148b3`, merged `021a09a`). `event`, `invite`,
  `irc_line`, `courier_fragment` and `frame` each have a checked-in seed corpus
  under `fuzz/corpus/`, with `fuzz/.gitignore` un-ignoring that corpus. The
  smoke was not run in this window.
* **Roles UI, moderation writes and threads** (`00ffef9`, `9073dee`,
  `7a37a4b`, `093171a` and earlier merges). The GUI has a roles tab, member
  role chips, an override editor and a role/moderation audit view wired to
  `Op::RoleWrite`. `Op::Moderation` enforces kick, ban, timeout and purge; a
  ban has **no lift action** (a timed ban expires, an indefinite ban stays until
  a future unban event exists). Threads are thread-kind channels created from a
  message, with model, store, IPC (`Op::CreateThread`, `Op::ListThreads`) and a
  GUI panel under the parent message.
* **Brand icons.** The tray now carries the hex-terminal badge at 16/22/24/32 px
  as ARGB32 pixmaps instead of a hand-drawn loading grid, the GUI window uses
  the bracket-prompt mark as its icon, and the desktop entry names `ovvc`. All
  of it is generated from the design SVGs by `scripts/gen-brand-icons.sh`;
  `packaging/icons` holds the PNG set, SVG sources and a Windows ICO.
* **Low-bandwidth profile** (`3cc773f`, merged `962a15a`). An opt-in
  `[low_bandwidth]` configuration profile and `ovvc --low-bandwidth` flag
  coalesce typing/presence/read markers to one send per second,
  DEFLATE-compress `Sync` response frames above 512 bytes and cap calls at
  `voice-low` with video and screen sharing disabled. It **keeps the same hybrid
  cryptography** as the default profile: every event stays Ed25519 + ML-DSA-65.
  The `signatures = "ed25519"` downgrade written earlier in this line is
  **withdrawn in the next change** and must not be used; the measured table in
  `docs/LOW-BANDWIDTH.md` keeps the Ed25519 column only as a record of that
  experiment. Default configuration is unchanged. The guild protocol moves to
  `/ovvc/5` (an `/ovvc/4` peer is refused) for the compressed response variant,
  and IPC moves to 11.7/34 for `Op::SetLowBandwidth`.
* **Membership admission is enforced and the supporting surface is in the tree.**
  `343e123` moves the guild protocol to `/ovvc/3`: `validate_import` refuses a
  non-membership event from an author who was not on the roster at the event's
  `(lamport, event_id)` position, `Hello` may carry a signed admission proof,
  and `Sync`/`Deliver`/`Control`/`Blob`/`Media` are gated. A single-use invite
  is refused on a second author, a `/ovvc/2` peer is refused with a message
  naming both versions, and a guild with no roster marker keeps running in
  legacy mode with a one-time warning until the founder adopts a roster. The
  warning names `ovvc guild adopt-roster <guild>`; that CLI subcommand is not in
  this tree, so `Store::adopt_roster` is the callable path. IPC moves to
  11.1/28 for `DaemonEvent::Resync { skipped }` (`91a5575`), so a frontend that
  lags reloads history instead of losing events silently. `ovvc-plugin` adds
  signed manifests, a policy floor, a minimal-root bubblewrap sandbox and a host
  runtime (`b4dca30`, `5ea05a6`), wired into the daemon (`93b4c2b`) for a
  slash-command hook and a notification rule under local `[plugins]` config,
  and
  `ovvc-irc` terminates TLS for a non-loopback listener (`b9baa0f`). The
  store/sharding data-loss fixes (`39524e2`, merged `dfaa3af`) keep a rebuilt
  guild shard and migrated blobs readable. The workspace suite is green again
  (`83baf79`, `194cea8`): 1460 passed, 0 failed, 0 ignored, exit 0,
  single-threaded with `OVVC_NET_ALLOW_LOCAL=1`; parallel or overlapping runs
  can flake on the star/voice media tests, so the suite is gated
  single-threaded. The first `ovvc-sdk` slice landed (`ba7962f`, merged
  `0f0b734`): attach/connect, history both directions, writes, a resync-aware
  subscription, streaming blobs and a capability handshake, plus the
  `set_typing`, `get_event`, `control_leave` and `start_dm_call` facade gaps.
  It is a skeleton: forward paging, true chunked blobs, read cursors,
  permissions, plugins and the HTTP/SSE bridge are not implemented.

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
* Control protocol 11, media key schedule 2 and IPC 11.0/27 (since moved to
  11.1/28 for `DaemonEvent::Resync`) for the hybrid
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
  recorded the admitted set; admission enforcement followed in `343e123`.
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
  decode, the audio loopback and the GUI, plus the five release-gate targets
  (`event`, `invite`, `irc_line`, `courier_fragment`, `frame`) with checked-in
  seed corpora (`2e148b3`, merged `021a09a`). The fuzz smoke has not been run in
  this window.
* Documentation for the architecture, the protocol, the media plane and the
  public roadmap.

* **Roles and permissions are enforced.** Stage 1-2 (`e330f8d`, merged
  `3a8954c`) added `RoleId`, the permission bits, `Role`/`RoleOverride`, the
  derived `@everyone` id, six guild-shard tables and a positional
  `ROLE_HISTORY`, at tags 33-44 (tags 20 and 32 are already taken by
  `RosterAdopted` and `MemberJoinedV2`). Stage 3 (`c8b085b`, merged `3f863fb`)
  adds one shared `authorize()` gate used by `validate_import` **and**
  `append_new_event`, closing the local write path's bypass, plus `Control`
  voice and `Media` gates. `@everyone` keeps the previous behaviour for a guild
  with no role events, the founder floor and administrator bypass are honoured,
  and a role cannot grant a bit its actor lacks. `VIEW_CHANNEL` stays
  presentation-only in v1 by decision, so it does not gate `Sync`/`Deliver`.
* **`ovvc guild adopt-roster`** (`839359c`, merged `21b1b93`) freezes a legacy
  guild's roster as its founder, flipping the capability line from
  `membership-auth: legacy` to `roster-v3` and enforcing admission from then on.
  IPC is 11.3 with flat counter 30.

* **SDK read surface** (`9bac915`, merged `612b929`): the SDK can page
  history forward as well as backward, read the local author's read watermark
  and mark it, and ask for the local author's effective permission bits in a
  channel. Four additive IPC ops behind capability names; `ReadCursor` answers
  only for the daemon's own identity and `Permissions` never returns another
  member's bits.

### Changed

* **The GUI is decluttered** (`5004a92`, merged `ec25e39`). No detail level
  shows E2EE, key epoch, trust, peer ids, listen sockets, transport acronyms or
  RTT/loss/relay counters. A chat or DM shows connected/reconnecting/offline and
  a plain peer count; a call says only "audio is flowing" or "audio is not
  reaching you", with a plain dropped-media warning. The full detail stays in
  the daemon log and `ovvc doctor`. A source-scan test keeps the removed
  vocabulary out, with render coverage at Simple, Advanced and Expert.
* Version 2 events use a tagged event kind, so an unknown kind is preserved and
  ignored instead of making the log undecodable. Version 1 events remain
  readable.
* The control protocol is version 11, the local IPC protocol is 11.7 with flat
  counter 34, and the guild protocol is `/ovvc/5` (an `/ovvc/4` peer is refused
  at the handshake). The policy format is version 2 and the configuration
  format is version 2.
* Sync is channel-aware at guild protocol `/ovvc/5`. `ChannelSync` asks for one
  channel's range with a per-channel cursor; `Sync` carries the guild skeleton
  plus visibility-filtered content; and `VIEW_CHANNEL` gates channel sync,
  content delivery and blob fetch instead of being presentation-only. A peer
  that speaks only `/ovvc/4` is refused at the handshake. The role cap is 64 and
  the per-target override cap is 32 (Q9b), and `OwnershipTransferred` has no
  writer in v1 (Q6b) though the tag still decodes on replay.
* Channel rename now requires `MANAGE_CHANNELS`, as the event model promised
  once roles existed. A guild with no role events keeps allowing it through the
  default `@everyone` bits; an administrator or the founder always can.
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

* **Voice call panel** (2026-12-11). The screen share was a fixed 170 px
  thumbnail; it now takes the panel width, follows the frame's aspect and is
  capped by the window, and the call panel scrolls so a stage and a tile grid
  stay reachable. A joined call no longer printed every participant three
  times: the duplicate `participants` line and the second `members` roster are
  gone, the tile captions carry speaking/mute/deaf/PTT, and a member sharing
  without a camera is no longer repeated as a blank tile. A caller watching a
  call without joining still gets the member roster.
* **Camera on by default** (2026-12-11). The multi-call `ovvc` product build
  now includes the V4L2 camera (`v4l2`), so the camera control works after one
  `cargo run` / `cargo build` instead of returning "this daemon build has no
  camera backend". Build hosts without libclang can use
  `--no-default-features --features all`; screen capture is unaffected.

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

* **Test status.** The last full single-threaded run, at `5100419`, recorded
  1650 passed / 0 failed / 0 ignored with `OVVC_NET_ALLOW_LOCAL=1`. Tests were
  paused for this documentation batch, so the current tree is not claimed
  green; re-run the full suite single-threaded before the gate.
* Video and screen sharing use VP9 over the encrypted media path. Real-hardware
  capture is unverified, and the source picker is unbacked-ui.
* Plugins are a library (`ovvc-plugin`): signed manifests, a policy floor, a
  minimal-root bubblewrap sandbox and a host runtime; the daemon loads a
  configured plugin for slash commands and notification rules, but there is no
  plugin control or directory browser, so the frontends hide the controls.
* Relay-only mode and hiding your IP are not implemented, and the frontends
  hide the controls.
* Channel deletion is not implemented, and the frontends hide the control.
  Avatar picking ships in the GUI and setup wizard.
* Guild policy is a read model and is not enforced.
* The local index is sharded by commune, and a deleted guild shard rebuilds
  from its log. Every member still replicates the full event log, though: there
  is no erasure-coded storage in the store, no history split across peers, the
  blob bucket count is fixed at 16, and `EVENTS_BY_ID` remains one global table.
  The standalone `ovvc-erasure` crate implements the coding layer but is not
  wired in. `index.legacy.redb` is kept until an operator verifies the migrated
  blobs.
* `seq`/`prev` is enforced for imported events (shape plus author-head linkage,
  with a recorded `PrevConflict`), but local writes still go through
  `append_new_event`, which does not run `validate_import`; the local path still
  relies on the writer holding the identity rather than on the roster gate.
* Roster admission is enforced (`343e123`) on imports and on every inbound
  `Sync`/`Deliver`/`Control`/`Blob`/`Media` request, but a guild with no roster
  marker runs in legacy mode until `Store::adopt_roster` is called. The daemon's
  warning names `ovvc guild adopt-roster <guild>`, a CLI subcommand that is not
  in this tree. Sync imports also still commit per event, so a large join is
  slow.
* Invite version 3 (`founder`, `invite_id`, `single_use`, `invitee`) is the
  current shape (`INVITE_VERSION = 3`); v1 and v2 still decode, and a pre-v3
  admission proof is refused. Single-use is enforced at import. The CLI does not
  expose `--single-use` or `--for <author>` yet.
* A lagging frontend is now told: the daemon writes `DaemonEvent::Resync
  { skipped }` (IPC 11.1/28, `91a5575`) and `ovvc-remote` maps its own `Lagged`
  to `ClientEvent::Resync`, so GUI and TUI reload instead of losing events
  silently (`245e550`).
* The IRC gateway terminates TLS and fails closed on a non-loopback bind
  without a certificate, a key and a token file (`b9baa0f`); a real
  non-loopback bind is not yet exercised. `+typing` is a NOTICE because
  `ovvc-remote` has no `set_typing`.
* Media keys rotate per epoch, not per message; key confirmation is explicit.
* The Windows transport is compile-checked and its named-pipe tests are gated
  to `#![cfg(windows)]`; the Windows runtime is not verified in this release
  line.
* Linux is the supported platform.
* Static musl is proven manually for the four headless binaries (`fd1d2db`);
  the GUI is a dynamic musl companion and there is no CI musl job. Packaging
  files exist, but no packaged or signed release has been built or published.
* A physical three-machine star, a distro first-run matrix and real-hardware
  audio/video capture are unverified.
