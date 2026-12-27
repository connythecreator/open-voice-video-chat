# OVVC 0.5.0 release gate

Status: release candidate, 2026-12-22. The `v0.5.0` tag is cut only when every
gate below is checked on the same commit that is tagged. The alpha
(`0.5.0-alpha.1`) was the baseline; the all-feature Wine gate has since run on
`9834c25` with every Windows test binary, the MSI install/uninstall and the
Linux suite green. Native Windows hardware checks moved to `0.10` by the
roadmap resolution, so the Windows runtime gate here is the Wine gate plus the
named-pipe and MSI checks; the real-hardware list below is kept for `0.10`.

## Code and CI

- [x] `main` Linux, fmt, check, clippy and tests green (`9834c25`; the version
      bump that follows changes metadata only).
- [x] Minimum supported Rust version green.
- [x] Windows MSVC check and named-pipe tests green on `main`.
- [ ] RustSec audit green; Dependabot, secret scanning and CodeQL findings
      either closed or accepted with a recorded reason.
- [x] Full `cargo test --workspace --locked -- --test-threads=1` on Linux and
      every Windows test binary under Wine at `9834c25`, not only the fast PR
      lane.

## Windows runtime (Wine gate; real hardware deferred to `0.10`)

- [x] The MSI installs per-user, creates the Start-menu shortcut, launches, and
      uninstalls cleanly under Wine (0.5.0 version check after the bump).
- [x] The GUI starts and the daemon runs over the named pipe; two-process
      suites cover commune create/join, DMs, voice, video and screen share.
- [ ] WASAPI capture and playback on real Windows 11 hardware, with a device
      switch and a 10-minute call: `0.10`.
- [ ] Media Foundation camera capture on real hardware: `0.10`.
- [ ] Native GDI screen share on real hardware: `0.10`.
- [ ] Tray: no Windows tray in this build; the daemon logs the notice and the
      limit is stated in the release notes: `0.10`.
- [ ] Native notifications on real Windows 11 hardware: `0.10`.
- [ ] A two-machine Windows call on real hardware: `0.10`.
- [ ] A manual two-machine pass on the release artifacts per
      `docs/MANUAL-TESTING.md` and `docs/MANUAL-TEST-DEVBUILD.md`.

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

- [x] Version bumped to `0.5.0` in the workspace, SDK and pins.
- [x] Dated `CHANGELOG.md` section, this gate document and the release notes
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
