# Architecture

ovvc is a local-first group chat and voice system. A **commune** is a guild, a
named group with channels, categories, members and a policy. Every commune is a
signed append-only event log that every member stores and verifies locally.
There is no required server, no central account and no central message store.
Members find each other with libp2p, sync the log directly, and carry voice
media over WebRTC or a libp2p fallback.

The design goal is that a commune keeps working when no other member is
reachable. Networking is an optimisation for convergence and presence, not a
precondition for reading or writing.

## Repositories

The system is built from four repositories over a fixed sibling checkout:

| Repository | Contents |
| --- | --- |
| `ovvc` | daemon, client facade, CLI, TUI, GUI, plugin host, IRC gateway, audio, video and RTC |
| `ovvc-utils` | the foundation: core, crypto, config, erasure, store, nat, media types, control, ipc, client-api, remote and net |
| `ovvc-server` | relay and multi-guild host |
| `ovvc-sdk` | documented client SDK over the daemon IPC |

`ovvc-utils` depends on no other repository. The other three depend on it by
path over `OVVC/{ovvc,ovvc-utils,ovvc-server,ovvc-sdk}`. The server is a
headless multi-guild node built from `ovvc-net::node` and one `ovvc-store` root
per guild. The SDK speaks `ovvc-ipc` through `ovvc-remote`.

## Process model

One **daemon** per user and data directory owns the identity, the redb store
and every libp2p node. The daemon exposes a Unix domain socket, checks the
peer's OS uid, and is the only process that opens the store. That keeps redb
single-writer and lets the CLI, TUI and GUI run side by side against one
identity.

Frontends never open the event store. They send requests and receive events
over the local protocol in `ovvc-ipc`, and `ovvc-remote` wraps that protocol in
the same facade shape as the in-process `ovvc-client` API. The GUI starts a
daemon when none is listening, while the CLI and TUI attach to an existing one
or start a sibling daemon. `ovvc-irc` is an optional IRCv3 frontend over
`ovvc-remote`: it attaches like any other frontend, does not own identity or
open the store, and never writes a new event kind, because every accepted IRC
line becomes an ordinary event signed by the daemon's author.

```
+---------+   +---------+   +---------+
| ovvc cli|   | ovvc-tui|   | ovvc-gui|
+----+----+   +----+----+   +----+----+
     |             |             |
     +-------------+-------------+
   (all three are entry points of the one `ovvc` binary)
                   |  Unix socket, length-prefixed postcard
             +-----+------+
             | ovvc-daemon|
             +-----+------+
                   |
       +-----------+-----------+
       |                       |
  +----+----+            +-----+-----+
  | redb +  |            | libp2p    |
  | event   |            | transport |
  | log     |            +-----+-----+
  +---------+                  |
                         other members
```

## Crate map

The workspace is split so that a frontend, a storage backend and a transport
can each be replaced without dragging the others along. The foundation crates
in the table below (`ovvc-core` through `ovvc-net`) live in the sibling
`ovvc-utils` repository; the rest live here.

| Crate | Responsibility |
| --- | --- |
| `ovvc-core` | Identity, signed event model, ids, invites, attachments, policy types, timeline and the `Storage` trait |
| `ovvc-store` | Default storage backend: redb index plus segmented append-only event files |
| `ovvc-erasure` | Standalone Reed-Solomon k-of-n shard coding and Merkle shard manifests; not yet wired into the store |
| `ovvc-crypto` | X-Wing hybrid key agreement (X25519 plus ML-KEM-768), explicit key confirmation, ChaCha20-Poly1305 media sealing, key epochs and key topology |
| `ovvc-media` | Transport-free call state, topology, codec profiles, media packet, jitter buffer, level detection, loopback harness and audio pipelines |
| `ovvc-audio` | Opus 48 kHz mono, device backends, the mesh audio engine, the star hub mixer and the call service |
| `ovvc-rtc` | WebRTC audio/video transport and the custom sealed UDP media path (RTP, candidate exchange, punch and scan) |
| `ovvc-control` | Signed ephemeral control plane: roster, presence, typing, voice signalling, RTC signalling and the media election |
| `ovvc-net` | libp2p transport, sync protocol, mDNS, Kademlia, relay/DCUtR, and port mapping through `ovvc-nat` |
| `ovvc-client` | Frontend facade composing `ovvc-core`, `ovvc-store` and `ovvc-net` |
| `ovvc-ipc` | Local daemon/client protocol and its Unix socket transport |
| `ovvc-remote` | Daemon-attached facade shared by the three frontends |
| `ovvc-config` | Layered TOML configuration, profiles and validation |
| `ovvc-theme` | Shared `theme.toml` palette for the frontends |
| `ovvc-plugin` | Signed plugin manifests, the policy floor, the bubblewrap sandbox and the host runtime; the daemon loads configured plugins and exposes a slash-command and notification hook |
| `ovvc` | Multi-call front door: one binary that runs the window, terminal client, daemon, CLI or IRC gateway by `argv[0]` or first word |
| `ovvc-daemon` | The per-user process that owns state, networking, audio and the control session |
| `ovvc-cli` | Headless CLI binary (also reached as `ovvc <command>`) |
| `ovvc-tui` | Terminal frontend |
| `ovvc-gui` | egui desktop frontend |
| `ovvc-irc` | Optional IRCv3 gateway frontend over `ovvc-remote` |
| `ovvc-server` | Optional libp2p relay server |

Dependency direction is downwards in that table. `ovvc-core` has no internal
dependency, and no frontend depends on a transport or a device API directly.

## Event log and storage

An **event** is the only durable unit. A guild creation, a channel creation, a
message, a reply, an edit, a delete, a reaction, a read marker, a member join,
a profile update or a direct-message announcement is an event with the same
envelope.

* **Identity.** An Ed25519 keypair is the author identity. The public key is
  the author id, and the same key derives the libp2p transport identity, so a
  peer connection pins the author key at the transport layer.
* **Envelope.** Each event carries a version, guild id, optional channel id,
  author id, author sequence number, Lamport clock, timestamp, the previous
  event id from that author and a signed body.
* **Versioning.** Event version 2 stores the event kind as a `(tag, payload)`
  pair, so an unknown kind is preserved and ignored instead of making the log
  undecodable. Version 1 events remain readable and verifiable forever.
* **Canonical encoding.** Signed bytes are postcard encoded and decoded with an
  exact re-encode check, so a value with trailing bytes or a non-canonical
  varint cannot claim an identity it does not have.
* **Validation before indexing.** The store verifies the signature, the
  supported version, the guild and channel relationship, per-kind structural
  rules, size caps, the Lamport range, the `seq`/`prev` shape and head linkage,
  and the timestamp skew window before an event enters the index. Every author
  has one head per commune in `AUTHOR_STATE`; an imported event whose `prev` is
  not that head is refused as a fork, recorded as a one-row `PrevConflict`, and
  a replay of an already-stored event is a duplicate before the head check.
  Local writes build `seq`/`prev` from the same state and apply the per-kind
  field rules at the call sites, but `append_new_event` does not run
  `validate_import`, so a local write is trusted because the caller holds the
  identity, not because it passed the roster gate.
* **Bounded history.** An `EventKind::Unknown` payload is capped at the 16 KiB
  message-body limit, and one author may add at most 200,000 events to a
  commune, after which imports fail with the stable `author log budget
  exhausted` error. The cap is checked on import only, so a local author is not
  locked out mid-session.
* **Log recovery.** Each record carries a trailing CRC32C. A torn tail is
  truncated to the last good record; an interior checksum failure is a hard
  `corrupt event log` error instead of a silent skip. A durable recovery cursor
  lets a reopen index only the missing suffix (2.0 ms versus 454-596 ms for a
  full 4006-event replay in the proof run).
* **Roster admission, enforced.** The store keeps `MEMBER_HISTORY` and answers
  `author_was_member_at(guild, author, (lamport, event_id))`, and a founder can
  write a `RosterAdopted` marker (reserved tag 20 `Unknown`). Once a guild has
  adopted a roster (the marker, or an applied `MemberJoinedV2`), `validate_import`
  refuses any non-membership event whose author was not on the roster strictly
  before that `(lamport, event_id)` position. Membership events are the
  exception, because the join itself is what admits the author; the founder is
  exempt because the creation event predates its own join. A `MemberJoinedV2`
  carries an `AdmissionProof` from a version 3 invite: the proof must bind the
  guild, author and invite, name this guild's founder, and (for a single-use
  code) not already have admitted a different author. A guild with no marker
  runs legacy mode: it keeps working, prints one warning, and
  `ovvc guild adopt-roster <guild>` freezes the current roster as the founder
  (IPC op `AdoptRoster`), after which admission is enforced.
* **Storage layout.** The event segment logs are canonical: one append-only
  directory per commune under `guilds/<guild_hex>/events`, unchanged by
  sharding. The redb files are indexes and can be rebuilt from those logs;
  opening a store scans and verifies the log before serving it.
* **Sharded index.** `index.redb` is a small meta shard holding `GUILDS`, the
  global `EVENTS_BY_ID` directory and guild metadata claims. Each commune's
  channels, members, per-guild event indexes, clocks, read markers, categories
  and layout live in `shards/<guild_hex>.redb`, created on demand. Attachment
  bytes live in `blobs/<nn>.redb`, one of 16 buckets chosen by the high nibble
  of the BLAKE3 content hash. `EVENTS_BY_ID` maps an event id to a 48-byte
  `EventRef` (32-byte guild id plus 16-byte `EventLocation`), because a
  location is unique only inside one guild's log.
* **Sync cursor.** Pagination uses `(lamport, event_id)` as an exclusive lower
  bound, not a bare Lamport clock, so a tie group that straddles a page
  boundary cannot lose events.

The shard invariant is that the guild and meta shards are indexes over the
canonical logs, so a lost guild or meta shard is rebuilt by rescanning that
guild's events. The proof run deleted `shards/<guild_hex>.redb` and reopened in
408 ms with 4006 events, 2 members and 2 channels restored. The blob shards are
the exception and are **primary storage**: `BLOBS` holds the attachment bytes
and cannot be rebuilt from the event logs. The pre-sharding `index.redb` is
therefore migrated by copying its `BLOBS` into the blob shards before it is
renamed to `index.legacy.redb`; the proof run copied one attachment and read it
back after the upgrade. `index.legacy.redb` is kept until an operator verifies
the copy. Remaining limits: `EVENTS_BY_ID` is still one global table in
`index.redb`, the blob bucket count is fixed at 16, and the store has no erasure
coding (the standalone `ovvc-erasure` crate is not wired in) or history split
across peers yet, so every member still replicates the full event log.

The `Storage` trait is the boundary a different backend implements. The default
redb backend is one implementation, and a frontend can supply a custom backend
through `ovvc-client`.

## Networking

`ovvc-net` builds one libp2p node per connected commune. The node uses TCP with
Noise encryption and Yamux multiplexing, a request-response behaviour for the
sync protocol (`/ovvc/5`; a `/ovvc/4` peer is refused with a message naming both
versions), mDNS for local discovery, Kademlia for wider discovery, relay
and DCUtR for NAT traversal, and `ovvc-nat` for explicit port mapping over
UPnP, PCP and NAT-PMP.

Connections are deliberately conservative, and the address policy is
source-aware. Every dial is pinned to an expected peer id, a connected or
dialling peer is never dialled again, own and unusable addresses are removed,
and the announce list is ranked and capped. A configured `dial` or relay target
is trusted and may be any class. A peer-discovered target must be a usable IP
literal or DNS name plus TCP; from an untrusted source a DNS name is refused
outright, an own-host target (loopback, unspecified, `localhost`) is refused
unless `OVVC_NET_ALLOW_LOCAL` is set, and RFC1918 or IPv6 ULA peers are allowed
because they are ordinary LAN guild peers. Link-local (`169.254/16`,
`fe80::/10`) is still dropped by the multiaddr usability check, because a
multiaddr cannot carry the interface scope a link-local dial needs. Connection
limits bound established and pending connections per peer and across the node.

The daemon also bounds inbound work. `Sync`, `Deliver`, `Blob` and `Media` pass
a per-peer token bucket (burst 32, refill 16/s), a process-wide bucket (burst
512, refill 800/s) and a per-remote-IP bucket (burst 128, refill 64/s), with at
most 4 in flight per peer and 16 globally; overflow waits in a bounded queue (64
total, 8 per peer) and is dropped at 30 s. An in-flight slot is released as soon
as the store work finishes, and the drain skips a peer that cannot be admitted,
so a saturated peer does not block the queue. A blob is charged to the governor
and read once per transfer through a 2-entry cache; a store range API is the
recorded follow-up. A forwarded `Deliver` is capped at 8 in flight per peer, and
a sync page is not forwarded event by event because the receiver's periodic
resync covers the other peers. `Media` is accepted only from a peer that proved
the guild and whose peer id pins the packet's author; a mismatch is dropped and
rate-limited. A frontend IPC call defaults to a 30 s deadline (120 s for blobs),
and each connection runs at most 8 requests at once.

Every inbound `Sync`, `Deliver`, `Control`, `Blob` and `Media` request also
passes a membership gate. An author derived from the peer id must be on the
guild roster, or the connection must have presented a valid `Hello` admission
proof (`343e123`). A peer that is neither is refused on every one of those
paths, so a known guild id alone no longer reads or writes the log. A guild
with no roster marker is legacy and is let through after the one-time warning.

After an import, a newly learned event is forwarded to the other connected
members of that commune, with retry and backoff. A line topology A to B to C
therefore converges without a direct A to C link. A failed sync clears its
marker and retries with exponential backoff, strict progress is required, and
a periodic low-priority resync fills any gap.

## Control plane

The control plane is ephemeral. Presence, typing, call membership, codec
negotiation, WebRTC SDP and ICE exchange, media key announcements and the media
master/backup election are latency-sensitive, expire on their own, and would
bloat a log that every member replicates forever. They travel as signed control
frames instead of events.

Every control frame is versioned, signed by the sender's identity key, bounded
in size, and carries a timestamp and a nonce. A replay guard and a rate limiter
are applied per session, and a frame outside the clock-skew window is refused.
Session ids are derived deterministically, either from the guild id for
presence and typing, or from the guild and channel ids for a voice call.

The election keeps a master and a backup, with a lease, a heartbeat, a
freshness rule for promotion and a health window that can replace an unhealthy
master. A claim that is merely fresh before the old master expired is not
enough, because the candidate must prove positive liveness after the expiry.
The election `Priority` carries capacity fields such as CPU load, download
headroom, hardware encode and decode, active calls, RTT, loss and reachability,
so the hub is chosen on capacity as well as liveness.

The control plane contains no networking. The daemon decides how a frame
reaches a peer, and `ovvc-control` decides what it means.

## Media plane

Voice is described in detail in [MEDIA.md](MEDIA.md). The short version is that
`ovvc-media` owns the transport-free call state, `ovvc-crypto` owns the
pairwise sealing, `ovvc-audio` owns Opus and the devices, and `ovvc-rtc` owns
the WebRTC and custom UDP media transports. The daemon wires them into one call.

A two-member call is always a direct pair. An `Auto` scope keeps a mesh up to
six members, then moves to a flat star, and an explicit `Star` scope moves as
soon as a call has three members. In a star, a leaf sends only to the hub and
receives only from the hub. The hub decodes each leaf once, mixes a separate
downlink for each listener, and never sends a leaf another leaf's encrypted
frame.

## Frontends and configuration

The CLI, TUI, GUI and optional IRC gateway share the same daemon and the same
resolved configuration. The configuration loader applies built-in defaults, the
system file, system drop-ins in name order, the user file, the active named
profile, environment variables and explicit flags. Every struct uses serde
defaults and rejects unknown fields, so a misspelt key is an error, not a
setting that silently does nothing.

The GUI and TUI render the same phosphor terminal aesthetic and the same
detail levels. The GUI is an egui application, the TUI uses ratatui, and both
load a `theme.toml` or a named preset from `ovvc-theme`.

The visible v0.1 surface is text communes and direct messages, presence,
attachments, search, reactions, replies, edit and delete, themes, settings, the
setup flow, the network map, avatars, star voice, video and an optional IRCv3
gateway. The GUI exposes camera and
screen-share controls in a call and an avatar picker; the TUI does not expose
video controls. Both frontends hide relay-only, hide-my-IP, plugin, sandbox and
channel-deletion controls, and the policy view is read-only. The IRC gateway
exposes text channels over IRCv3 (see [README](../README.md)); its TLS listener
is implemented and required for a non-loopback bind, while the typing indicator
is not implemented in this pass.

## Security boundaries

* **Local socket.** The daemon checks the peer's OS uid before accepting a
  frontend, so another user on the same host cannot attach. The uid check is
  compiled on Linux and Android; any other Unix refuses to start rather than
  serve a socket it cannot authenticate. The socket is bound to a temporary
  path, chmod `0600` and renamed into place.
* **Daemon limits.** Control frames must name a derived or known session, and
  an unknown id is rejected before the hub can create state. The hub keeps at
  most 4096 sessions and evicts the oldest idle one. Inbound `Sync`, `Deliver`,
  `Blob` and `Media` are token-bucketed per peer, per remote IP and
  process-wide, capped in flight, and queued through one bounded deferred
  queue; they and `Control` also pass the membership gate. A frontend call
  times out after 30 s (120 s for blobs), and each connection runs at most 8
  requests at once.
* **Wire input.** Every event, control frame and IPC frame is bounded and
  parsed with a maximum size. Signatures are checked before state changes.
* **Display input.** Names and message bodies are sanitised before they reach a
  terminal or a log line, so control characters and bidi overrides cannot
  rewrite the screen or forge a log entry.
* **Media.** Each call has fresh X-Wing keys, each direction has its own
  ChaCha20-Poly1305 key and counter, and the nonce is the epoch and counter
  header. The shared secret is bound to the call, epoch, both authors, both
  encapsulation keys and the ciphertext, and media stays refused until the
  peer's confirmation tag verifies. A replay window rejects duplicates and
  out-of-window counters.
* **Trust boundary.** `ovvc-crypto` does not verify control-frame signatures
  itself. The daemon installs a peer's media key only after the signed frame
  carrying it has been verified.

## Current limits

The index is sharded by commune (`index.redb`, `shards/<guild_hex>.redb`,
`blobs/<nn>.redb`), and a deleted guild shard is rebuilt from the log; but every
member still replicates the full event log, there is no erasure-coded storage
and no split of history across peers, `EVENTS_BY_ID` stays one global table, and
the blob bucket count is fixed at 16. A standalone `ovvc-erasure` crate
implements Reed-Solomon k-of-n shard coding and a Merkle shard manifest, but it
is a library only and is not wired into the store. Roster admission is enforced
on imports and on every inbound network request (`343e123`), but a local write
through `append_new_event` still does not run `validate_import`, so the local
path relies on the caller having the identity rather than on the roster gate. A
guild that has not adopted a roster stays in legacy mode. Sync imports still
commit per event, so a large join remains slow. Guild policy is a read model, so
the axes are signed and visible but not yet enforced. Roles, moderation
(kick/ban/timeout/purge, with no ban lift) and threads are implemented through
the event model, store and IPC, and the GUI exposes the roles and threads
surfaces. Video is single-layer VP9 over the same media transports as voice, the
GUI exposes camera and screen-share controls, and the TUI does not yet. Camera
capture needs the `v4l2` feature, and real-hardware capture is unverified. The
plugin sandbox and host runtime exist (`crates/ovvc-plugin`, `5ea05a6`): signed
manifests, a capability allowlist, a minimal-root bubblewrap profile with a
tmpfs root, no network namespace and no access to the host home or data dir,
plus a host that enforces a wall-clock budget and refuses an unenforced memory
limit. The daemon loads configured plugins (`93b4c2b`) and exposes a
slash-command hook that can only request the invoking user's reaction, never
post a message, plus a notification rule that can only suppress the local
decision. Scheduled jobs and a UI for plugins are not wired, so the frontends
still hide plugin controls, and there
is no server-authoritative mode or relay-only path. Media
keys rotate per epoch, not per message, so there is forward secrecy for an old
epoch but no full ratchet; key confirmation is explicit. Media keys and event
signatures are hybrid (Ed25519 + ML-DSA-65), with legacy Ed25519-only records
still readable. The live audio backend
is PipeWire on Linux and is compiled only with the `pipewire` feature, while the
default build uses the null backend.

The IRC gateway terminates TLS (`b9baa0f`) and refuses a non-loopback bind
without a certificate, a key and a token file; only the validation path is
exercised, not a real non-loopback bind. `+typing` is a NOTICE because
`ovvc-remote` has no `set_typing`. Static musl is proven manually for
the headless multi-call binary and the relay (`fd1d2db`); the GUI is a dynamic
musl companion
because eframe `dlopen`s X11, Wayland and Vulkan, and there is no CI musl job.
Packaging files exist, but no packaged or signed release has been built or
published. A physical three-machine star, a distro first-run matrix and
real-hardware audio/video capture are unverified, as is the Windows named-pipe
runtime (`#![cfg(windows)]` tests are not run in this line).
