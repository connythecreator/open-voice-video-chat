# OVVC 0.5.0 release gate

Status: planning. The `v0.5.0` tag is cut only when every gate below is checked
on the same commit that is tagged. The alpha (`0.5.0-alpha.1`) is the baseline:
the Linux path is tested, Windows compiles, and Windows runtime and packaging
are still unproven.

## Code and CI

- [ ] `main` Linux, fmt, check, clippy and tests green.
- [ ] Minimum supported Rust version green.
- [ ] Windows MSVC check and named-pipe tests green on `main`.
- [ ] RustSec audit green; Dependabot, secret scanning and CodeQL findings
      either closed or accepted with a recorded reason.
- [ ] Full `cargo test --workspace --locked -- --test-threads=1` on Linux and
      the Windows runner for the release candidate, not only the fast PR lane.

## Windows runtime (real hardware, Windows 11)

- [ ] The MSI installs per-user, creates the Start-menu shortcut, launches, and
      upgrades/uninstalls cleanly.
- [ ] The GUI starts, creates and joins a commune, and the daemon runs over the
      named pipe.
- [ ] WASAPI capture and playback work with the default endpoints and a device
      switch; no xruns or clipping in a 10-minute call.
- [ ] Media Foundation camera capture works at the advertised formats and
      preserves aspect ratio.
- [ ] Native GDI screen share works, with source selection and correct aspect.
- [ ] Tray: ship a Windows tray, or explicitly hide the control and document
      the known limit.
- [ ] Native notifications: Windows toast, or a documented fallback that is not
      a dead toggle.
- [ ] A two-machine Windows call covers text, DMs, friends, voice, video and
      screen share.

## Basic feature smoke (Windows and Linux)

- [ ] Create and join a commune; text, edit, delete, reactions, replies,
      mentions and search.
- [ ] Friends and DM rail: requests, accept/decline, block, presence, notes.
- [ ] Voice join/leave, mute/deafen, input mode (open, PTT, voice activity),
      input sensitivity, noise gate, automatic gain, echo cancellation, mic
      test, push-to-talk, push-to-mute, priority speaker, output and per-user
      volume.
- [ ] Camera on/off at 480p/720p/1080p and 15/30/60 fps, screen share
      start/stop with system audio and fullscreen, hardware encoder selection
      and fallback, bitrate ceiling, streamer mode.
- [ ] Settings and network: transport choices persist, NAT state is shown, and
      a reconnect is never silent.
- [ ] CLI and TUI attach to the same daemon over the resolved endpoint.
- [ ] The setup flow and the settings it writes match what a fresh install
      needs.

## Release engineering

- [ ] Version bumped to `0.5.0` in the workspace, SDK and pins.
- [ ] Dated `CHANGELOG.md` section, this gate document and the release notes
      agree on the same feature set.
- [ ] Release artifacts: Windows MSI, AppImage, deb, rpm and Arch package, with
      `SHA256SUMS`.
- [ ] The release is marked stable (`latest`), not a pre-release; the tag is
      annotated and points at the reviewed `main` commit.
- [ ] A fresh Windows user can install, launch, join a call and leave without a
      daemon restart or a manual file edit.

## Known limits to state in the notes

- macOS is not built in this release.
- The Windows tray is not shipped yet; the daemon logs a notice and continues
  without one.
- The plugin host remains disabled by default and the sandbox is still being
  hardened.
- Screen capture on Linux X11 still uses the FFmpeg `x11grab` path; Windows GDI
  capture is native.
- Any accepted upstream advisory stays listed in `.cargo/audit.toml` with its
  removal condition.
