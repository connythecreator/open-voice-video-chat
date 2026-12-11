# ovvc

ovvc is a local-first, peer-to-peer chat and voice application, a Discord-style
workspace with no required server, where every commune is a signed append-only
event log that members replicate directly to each other.

A **commune** is what the UI calls a guild, a named group with channels,
categories, members and a policy. Each member keeps the full log on their own
machine, verifies every signature before indexing an event, and syncs with
other members over libp2p. Voice calls are end-to-end encrypted, use a direct
pair for two people, a full mesh for small calls, and a flat star with an
elected hub and per-listener mixing for larger calls.

This tree is the v0.1 development line. Nothing is tagged or published yet.

## What v0.1 implements

The v0.1 surface is text communes and direct messages, presence, attachments,
search, reactions, replies, edit and delete, themes, settings, the setup flow,
the network map, star voice, video, avatars and an optional IRCv3 gateway.

* **Signed, replicated history.** Guilds, channels, categories, messages,
  replies, mentions, edits, deletes, reactions, reads, member profiles and
  direct messages are Ed25519-signed events in an append-only log. A peer
  verifies and validates an event before it enters the local store.
* **Enforced membership admission.** The guild protocol is `/ovvc/4`. A guild
  that has adopted a roster refuses content from an author who was not on it at
  the event's `(lamport, event_id)` position, `Hello` may carry a signed
  admission proof from a version 3 invite, and `Sync`, `ChannelSync`, `Deliver`,
  `Control`, `Blob` and `Media` require a roster member or that proof. A
  single-use invite is refused on a second author, and a `/ovvc/3` peer is
  refused with a message naming both versions. `VIEW_CHANNEL` is a real gate on
  the channel-scoped path: a channel sync, delivery into a channel, and a blob
  reachable only from a hidden channel are refused with a stable error.
* **Local-first operation.** A commune with no reachable peer still works from
  the local store, and the next sync fills the gaps.
* **Peer-to-peer networking.** libp2p over TCP with Noise and Yamux, a
  request-response sync protocol, mDNS, Kademlia discovery, relay and DCUtR
  hole punching, and explicit port mapping over UPnP, PCP and NAT-PMP.
* **Text and direct messages.** Communes, categories, text channels, messages,
  replies, mentions, edits, deletes, search, reactions, read markers,
  content-addressed attachments up to 25 MiB, member profiles and one-to-one
  conversations.
* **Presence and setup.** Display names, about text, pronouns and links,
  presence, typing indicators, the first-run setup flow and the network map.
* **Avatars.** A member picks an image for their profile, and the daemon stores
  it as a content-addressed attachment that other members fetch and cache. The
  setup wizard and the profile editor both offer the picker.
* **Star voice.** 48 kHz mono Opus, end-to-end encryption with per-call X-Wing
  hybrid key agreement (X25519 plus ML-KEM-768) and ChaCha20-Poly1305, a direct
  pair for two members, a mesh up to six members, and a flat star above that
  with an elected hub that decodes each leaf once, mixes per listener and
  re-encrypts a separate downlink. The
  frontends report the real `media star` path and the `keys leaf->hub` key
  rule.
* **Video and screen sharing.** Camera and screen capture feed a realtime VP9
  encoder, and the access units travel over the same encrypted media
  transports as voice. The GUI exposes `[camera]` and `[screen]` controls in a
  call, a late joiner asks the capture service for a fresh keyframe, and the
  star hub forwards the origin author's frame to the other leaves. Camera
  capture on Linux needs the daemon built with the `v4l2` feature, and screen
  capture uses the desktop portal or FFmpeg.
* **Three media transports.** WebRTC through `str0m` (audio and video), a
  custom sealed UDP path that carries audio and video over one socket per peer
  with per-packet encryption, signed NAT candidate exchange, punching and a
  predicted-port scan, and a libp2p media fallback. All three carry the same
  encrypted packet.
* **One daemon, several frontends.** The daemon owns the store, the identity
  and every network node, and the CLI, TUI and GUI attach over a local Unix
  socket. The GUI starts a daemon when none is running.
* **An optional IRCv3 gateway.** `ovvc-irc` is an opt-in frontend over
  `ovvc-remote`: it never owns identity and never writes a new event kind, and
  every accepted IRC line becomes an ordinary ovvc event signed by the daemon's
  author. It terminates TLS when `tls_cert`/`tls_key` are configured and requires
  TLS plus SASL for any non-loopback bind; the typing indicator is not
  implemented (see below).
* **Themes and settings.** Built-in defaults, a system file, system drop-ins, a
  user file, a named profile, environment variables and flags, in that order.
  Themes load from `theme.toml` or a named preset.
* **A supporting relay server.** `ovvc-server` provides a libp2p relay for
  peers that cannot connect directly. It is never required by a commune, and
  there is no relay-only mode.
* **A null audio backend.** The whole audio path runs without a sound card,
  which is what the CI and the multi-daemon tests use.

## What v0.1 does not implement

The TUI does not expose video, camera or screen-share controls yet, and both
frontends hide relay-only, hide-my-IP, plugin, sandbox and channel-deletion
controls. The policy view is read-only.

* **Video in the TUI.** The GUI carries camera and screen share, the TUI does
  not. Video is single-layer VP9, and a hardware encoder that emits several
  spatial layers in one access unit is not supported.
* **Plugins.** `ovvc-plugin` provides signed manifests, a policy floor, a
  minimal-root bubblewrap sandbox and a host runtime as a library (`5ea05a6`,
  `b4dca30`). It is not wired into the daemon, so there is no plugin loader,
  plugin control or directory browser yet.
* **Policy enforcement.** Guild policy is a signed, versioned read model. The
  settings and policy views are read-only, and enforcement, signed policy
  events and policy-driven media keys are not in v0.1.
* **Roster adoption.** A guild with no roster marker (`RosterAdopted` or an
  applied `MemberJoinedV2`) keeps working in legacy mode and logs a warning the
  first time it imports or serves a request. `ovvc guild adopt-roster <guild>`
  freezes the current roster as the founder (IPC op `AdoptRoster`), after which
  admission is enforced for that guild.
* **Server-authoritative communes and history sharding.**
  The storage trait and the event model leave room for a server-authoritative
  mode, but it is not implemented. The local index is sharded by commune
  (`index.redb`, `shards/<guild_hex>.redb`, `blobs/<nn>.redb`): a deleted guild
  shard rebuilds from the log, and a legacy `index.redb` migration copies its
  blobs into the blob shards. Every member still replicates the full event log,
  though: there is no erasure coding and no split of history across peers,
  `EVENTS_BY_ID` stays one global table, and the blob bucket count is fixed at
  16. The IRC gateway terminates TLS and refuses a non-loopback bind without a
  certificate, a key and a token file; a real non-loopback bind is not yet
  exercised. `+typing` is a NOTICE.
* **Relay-only mode, hiding your IP and channel deletion.**
* **Windows and WSL parity.** The daemon and the CLI, TUI and GUI cross-check
  for `x86_64-pc-windows-msvc` and attach over a per-user named pipe, with a
  DACL and SID check that is compile-checked and a named-pipe end-to-end test
  that is `#![cfg(windows)]`. The Windows runtime is unproven in this release
  line: WASAPI audio, WGC capture, a Windows tray, packaging and a two-machine
  Windows test are still open, so Linux remains the supported platform for
  v0.1.
* **Mobile and web frontends.**

## Prerequisites

* **Rust 1.95 or newer.** That is the real workspace floor because the locked
  egui 0.37 and eframe 0.37 stack requires it. Install with
  [rustup](https://rustup.rs/).
* **No C compiler or CMake is needed for the default build.** The Opus, Noise,
  WebRTC and DTLS certificate paths are pure Rust. pkg-config is required by the
  GUI build and the live audio backend.
* **Linux GUI development libraries** for the desktop client. On Debian or
  Ubuntu:

  ```sh
  sudo apt-get install pkg-config \
    libx11-dev libxcursor-dev libxi-dev libxrandr-dev libxkbcommon-dev \
    libwayland-dev libegl1-mesa-dev libgl1-mesa-dev libvulkan-dev
  ```

* **A Vulkan driver** for the GUI tests. The software rasteriser is enough:

  ```sh
  sudo apt-get install mesa-vulkan-drivers
  ```

* **PipeWire development headers** only if you want the live audio backend.
  `scripts/audio-dev-env.sh` stages them under `target/` without root, or
  install `libpipewire-0.3-dev` and `libspa-0.2-dev` with your package
  manager.

## Build

```sh
cargo build --release
```

The binaries land in `target/release`:

| Binary | Purpose |
| --- | --- |
| `ovvc` | Headless CLI |
| `ovvc-tui` | Terminal client |
| `ovvc-gui` | egui desktop client |
| `ovvc-daemon` | Local store, IPC server and network node |
| `ovvc-irc` | Opt-in IRCv3 gateway over `ovvc-remote` |
| `ovvc-server` | Optional libp2p relay |

For the musl build scripts, installation, the systemd user unit, the desktop
entry and the signed-release skeleton, see
[docs/PACKAGING.md](docs/PACKAGING.md). Static musl is proven manually for the
four headless binaries (`fd1d2db`), but the GUI is a dynamic musl companion,
there is no CI musl job, and no packaged or signed release has been built or
published.

The default build uses the silent null audio backend. Build the daemon with
the live PipeWire backend when the headers are staged:

```sh
source scripts/audio-dev-env.sh
cargo build --release -p ovvc-daemon --features pipewire
```

## Run

The desktop client starts its own daemon, so this is the shortest path:

```sh
cargo run -p ovvc-gui
```

The terminal client attaches to the same daemon:

```sh
cargo run -p ovvc-tui
```

A headless first run looks like this:

```sh
cargo run -p ovvc-cli -- init
cargo run -p ovvc-cli -- guild create "my commune"
cargo run -p ovvc-cli -- channel create "my commune" general
cargo run -p ovvc-cli -- send "my commune" general "hello"
cargo run -p ovvc-cli -- chat "my commune" general
```

To invite a second machine, give the commune a dialable address and mint a
signed invite:

```sh
cargo run -p ovvc-cli -- guild invite "my commune" \
  --peer /ip4/203.0.113.10/tcp/41000
```

The other machine joins with the printed code:

```sh
cargo run -p ovvc-cli -- guild join '<invite code>'
```

A join waits up to 30 s for the inviter's first answer (a cold daemon start
plus the first dial), then up to 180 s for a large history to finish before it
gives up.

`ovvc doctor` prints local health checks, `ovvc config show` prints the
resolved configuration, and `ovvc --help` lists the rest. Data lives in the
platform data directory, or wherever `OVVC_DATA_DIR` or the configuration
points.

Voice channels are created from the GUI or TUI, then joined with
`ovvc voice "my commune" join <channel>` or the matching frontend command.

## Test

The unit and integration suite runs with:

```sh
OVVC_NET_ALLOW_LOCAL=1 cargo test --workspace -- --test-threads=1
```

`OVVC_NET_ALLOW_LOCAL=1` lets the loopback libp2p tests dial two daemons on one
host; the network address policy refuses an own-host target without it. The
recorded result on `92844eb` is **1460 passed, 0 failed, 0 ignored, exit 0**,
with no leaked daemons, when run single-threaded. Run it that way: several
daemon tests start real processes and real libp2p links, and parallel or
overlapping runs can flake on the star/voice media tests, which is why the gate
runs the suite single-threaded.

Focused media verification:

```sh
scripts/star-media-verify.sh          # star key rule and three-daemon star media
scripts/star-media-verify.sh --direct # two-person libp2p and WebRTC calls
scripts/star-media-verify.sh --all    # the above plus takeover and jitter
scripts/manual-udp-call.sh            # two isolated GUI clients on the custom UDP path
```

These start multiple processes and daemons on one host. A physical
three-machine star call with a real takeover and leaf rejoin is still
unverified, as is real-hardware audio and video capture.

Infrastructure tests that need a display, DBus, a pseudo terminal or a Vulkan
rasteriser:

```sh
scripts/test-all-infra.sh
```

Fuzzing uses `cargo-fuzz` and the nightly toolchain:

```sh
cargo install cargo-fuzz
cargo +nightly fuzz run fuzz_event
```

## Documentation

Development happens in this checkout, which has no git remote. The published
tree is a separate `open-voice-video-chat` checkout, and
[CONTRIBUTING.md](CONTRIBUTING.md#repositories) describes how changes move
between them.

* [Architecture](docs/ARCHITECTURE.md)
* [Protocol](docs/PROTOCOL.md)
* [Protocol and format versions](docs/VERSIONS.md)
* [Media](docs/MEDIA.md)
* [Roadmap](docs/ROADMAP.md)
* [Contributing](CONTRIBUTING.md)
* [Security policy](SECURITY.md)
* [Changelog](CHANGELOG.md)

## License

Licensed under either of

* Apache License, Version 2.0, see [LICENSE-APACHE](LICENSE-APACHE)
* MIT license, see [LICENSE-MIT](LICENSE-MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in this project by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
