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


## Documentation

* [Architecture](docs/ARCHITECTURE.md)
* [Protocol](docs/PROTOCOL.md)
* [Media](docs/MEDIA.md)
* [Roadmap](docs/ROADMAP.md)
* [Contributing](CONTRIBUTING.md)
* [Security policy](SECURITY.md)
* [Changelog](CHANGELOG.md)

## License
