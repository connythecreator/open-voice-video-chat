# Roadmap

This is the public roadmap for ovvc. It describes the direction and the next
pieces of work without promising dates. The project is pre-1.0, so a minor
version may still change a wire format and refuse an older peer at the
boundary.

## v0.1, the first coherent release

The v0.1 line is feature-complete enough to use for a small commune on Linux.

* Signed, replicated communes, channels, categories, messages, replies,
  mentions, edits, deletes, reactions, read markers, search and attachments.
* Roster admission enforced on imports and on every inbound sync, delivery,
  control, blob and media request, with signed admission proofs for a v3 invite
  and a legacy path for a guild that has not adopted a roster.
* Member profiles, presence, typing and direct messages.
* End-to-end encrypted voice with Opus, hybrid X-Wing key agreement (X25519
  plus ML-KEM-768) and explicit key confirmation, a direct pair for two
  members, a mesh up to six members, and a flat star with an elected hub and
  per-listener mixing above that.
* Adaptive Opus Standard and Low voice profiles, with each sender choosing
  from signed loss reports and the star hub choosing per listener, both
  decoded at 48 kHz.
* Camera and screen-share video over a realtime VP9 encoder, carried by the
  same encrypted media transports as voice.
* WebRTC and libp2p media transports, a libp2p relay server, and a null audio
  backend for tests.
* CLI, TUI and GUI frontends over one daemon and one local protocol, with the
  first-run setup flow and the network map.
* Layered configuration, profiles, settings and themes.
* Fuzz targets for announcements, invites, events, media packets, audio
  decode, the audio loopback and the GUI.

Before v0.1 is tagged, the remaining work is mostly validation and release
engineering, not new product surface:

* A physical three-machine star call, with one machine as the hub, a takeover
  and a leaf rejoin, on the same build that CI tests.
* A repeatable two-machine setup guide and a first-run check on the supported
  Linux distributions.
* A release build and packaging pass for the CLI, TUI, GUI and daemon, with the
  system-library requirements written down.
* A final pass over the public documentation and the repository history, so no
  local note, personal path or test artifact is published.

## Next

### Media

* Codec 2, so a link too weak for narrowband Opus can use the 2 kbps
  push-to-talk tier.
* IPv6 ICE candidates, a cheaper per-peer stats path, and clearer recovery when
  a hub changes mid-call.
* Hybrid Ed25519 plus ML-DSA signatures for identity and control frames; event
  signatures are already hybrid in v0.1. A per-message ratchet for media, whose
  hybrid KEM and explicit confirmation shipped with the v0.1 line.

### Communes and policy

* Signed policy events and actual enforcement of the guild policy, so the
  existing read model becomes a rule the daemon applies.
* A clearer member and role model beyond the shipped roles surface, including
  ban lifts and delegated administration. Signed kick/ban/timeout/purge events
  and their enforcement already ship in v0.1.
* Attachment retention and cleanup controls, and a cold-storage path behind the
  existing `Storage` trait.

### Scale

* Sharding a commune across members and erasure-coded cold storage, so a very
  large commune does not require every member to hold every event.
* An optional self-hosted server for communes that outgrow direct replication,
  likely past roughly 15 active members. The server stays optional forever, and
  a commune must remain usable without it.
* Server-assisted and server-authoritative communes, which are already named in
  the policy types but are not implemented.

### Platform

* macOS and Windows builds, with the same event model and media path, once the
  Linux and star media work has settled. The Windows port is merged into
  `main`: the daemon and frontends cross-check for `x86_64-pc-windows-msvc`,
  attach over a per-user named pipe and have a named-pipe end-to-end test,
  while audio and video capture, the tray, packaging and a two-machine
  Windows test are still open.
* A web or mobile frontend built on the `ovvc-client` facade, with no change to
  the daemon protocol beyond what the version rules already allow.

### Developer experience

* Package builds for the common distributions and a signed release channel.
* More real-process tests for the two-machine and three-machine paths, and a
  smaller CI matrix for the long-running media checks.

## Not planned for v0.1

* A mandatory central server, a central account or a hosted message store.
* Telemetry.
* A mobile or web frontend.
* Full Windows and WSL parity.
* Plugin control or a directory browser in the frontends. The signed-manifest,
  sandbox and host runtime library exists (`ovvc-plugin`), and the daemon loads
  configured `[plugins]` directories for its slash-command and notification
  hooks.
* Relay-only mode or hiding your IP.
