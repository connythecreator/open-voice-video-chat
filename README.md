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

The current release line is **0.5.0-alpha.1**. It is an alpha: build it from
source, expect the wire and on-disk formats to move, and do not treat it as
production-hardened.

## Prerequisites

* **Rust 1.95 or newer.** That is the workspace floor because the locked egui
  and eframe stack requires it. Install with [rustup](https://rustup.rs/).
* **pkg-config, clang and libclang.** The default V4L2 camera build generates
  bindings with bindgen. A build host without libclang can leave the camera out
  and keep screen capture:

  ```sh
  cargo build --release --no-default-features --features all
  ```

* **Linux GUI development libraries** for the desktop client. On Debian or
  Ubuntu:

  ```sh
  sudo apt-get install build-essential pkg-config clang libclang-dev \
    libx11-dev libxcursor-dev libxi-dev libxrandr-dev libxkbcommon-dev \
    libwayland-dev libegl1-mesa-dev libgl1-mesa-dev libvulkan-dev
  ```

  No CMake is needed. The media stack links no C codec library: ALSA is loaded
  at runtime and the default build has no C audio dependency.

* **A Vulkan driver** for the GUI tests. The software rasteriser is enough:

  ```sh
  sudo apt-get install mesa-vulkan-drivers
  ```

* **PipeWire development headers** only if you want the live PipeWire backend
  instead of the runtime-loaded ALSA backend:

  ```sh
  sudo apt-get install libpipewire-0.3-dev libspa-0.2-dev
  cargo build --release --features pipewire
  ```

## Quick start

With the prerequisites installed:

```sh
git clone https://github.com/connythecreator/open-voice-video-chat.git
cd open-voice-video-chat
cargo build --release
./target/release/ovvc
```

`cargo run` opens the same window. The first window walks through identity and
profile setup and starts a private daemon. `ovvc` is one multi-call binary:
`ovvc gui`, `ovvc daemon`, `ovvc tui`, `ovvc cli` and `ovvc irc` select a
component. The Linux packages also install the short names (`ovvc-gui`,
`ovvc-tui`, …) as symlinks to it; the Windows installer exposes only
`ovvc.exe`, so use the subcommands there.

Useful first commands:

```sh
./target/release/ovvc doctor
./target/release/ovvc guild create "My commune"
./target/release/ovvc guild list
./target/release/ovvc send <guild> general "hello"
```

A normal build includes the window, terminal client, daemon, CLI, IRC gateway
and the V4L2 camera source. A headless build drops the graphics stack:

```sh
cargo build --release --no-default-features --features cli,daemon,tui,irc
```

## Supported platforms

* **Linux** is the supported platform. The CI job builds and tests on Linux
  with X11, Wayland and the software Vulkan driver.
* **Windows** compiles, with WASAPI audio, Media Foundation camera capture, GDI
  screen capture and a named-pipe local transport. The runtime is not yet
  verified end to end, so Windows is experimental in this alpha.
* **macOS** is not supported yet.

## What is in this alpha

* A signed, append-only commune log with Ed25519 identity and hybrid
  Ed25519 + ML-DSA-65 event signatures, canonical encoding, verify-before-index
  storage and a `(lamport, event_id)` sync cursor.
* Communes, categories, text and voice channels, threads, messages, replies,
  mentions, edits, deletes, reactions, read markers, search and
  content-addressed attachments up to 25 MiB.
* Member profiles and avatars, presence, typing indicators, direct messages,
  roles, permissions and moderation actions.
* End-to-end encrypted voice with per-call X-Wing key agreement
  (X25519 + ML-KEM-768), explicit key confirmation, Opus, adaptive voice
  profiles, mute/deafen/push-to-talk and a low-bandwidth profile.
* A direct pair for two members, a mesh for small calls, and a flat star with
  an elected hub and per-listener mixing for larger calls.
* VP9 video and screen sharing over WebRTC and a sealed UDP media path, with
  per-packet encryption for the custom path.
* libp2p networking with TCP, Noise, Yamux, request-response sync, mDNS,
  Kademlia, relay/DCUtR and UPnP/PCP/NAT-PMP, plus a read-only host firewall
  check.
* GUI, TUI, CLI and optional IRC gateway over one daemon, layered
  configuration, named profiles, themes, a first-run setup flow and a network
  map.
* Fuzz targets for the event, invite, IRC line, courier fragment and frame
  parsers.

## Alpha limitations

* The wire, IPC, configuration and on-disk formats can still change between
  alpha releases. A peer that speaks an older protocol is refused at the
  boundary rather than misread.
* No signed release has been published yet; this alpha is built from source.
* Every member still replicates the full event history. There is no sharded
  history or erasure-coded store, and the standalone erasure-coding crate is not
  wired into storage.
* Guild policy is a signed read model, not a fully enforced rule set. Some
  planned controls, including relay-only mode, hide-my-IP, channel deletion and
  the plugin browser, are hidden or compiled out of a default build.
* Media keys rotate per epoch, not per message, and there is no per-message
  ratchet.
* Real-hardware audio and video capture, a physical three-machine star call and
  the Windows runtime are unverified in this alpha.
* There has been no independent security audit. See the
  [security policy](SECURITY.md).

## Documentation

* [Documentation index](docs/README.md)
* [Architecture](docs/ARCHITECTURE.md)
* [Protocol](docs/PROTOCOL.md)
* [Protocol and format versions](docs/VERSIONS.md)
* [Media](docs/MEDIA.md)
* [Roadmap](docs/ROADMAP.md)
* [Manual testing](docs/MANUAL-TESTING.md)
* [Contributing](CONTRIBUTING.md)
* [Security policy](SECURITY.md)
* [Changelog](CHANGELOG.md)

## License

ovvc is licensed under **GPL-3.0-only**. The full text is in [LICENSE](LICENSE).

Releases up to and including `0.5.0-alpha.1` were published under the MIT or
Apache-2.0 terms. Those releases remain available under them, and the old texts
are kept in [LICENSES/](LICENSES/README.md). This relicensing is retrospective:
it applies from this commit forward and does not change the terms of an earlier
tag or artifact.
