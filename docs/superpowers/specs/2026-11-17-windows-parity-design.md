# Windows parity design

## Intent

Bring the Windows port onto current `main` so the daemon and every frontend
build for `x86_64-pc-windows-msvc`, the local transport works over a named
pipe, and Linux behaviour does not move. The work lives in a separate worktree
on the `windows-parity` branch so `main` stays Unix until the port has been
verified.

The source is branch `windows` (worktree `../ovvc-win`, commit `f8bb927`) and
its untracked note `WINDOWS.local.md`. That slice was written against a fork
point 76 commits behind `main`, before the IPC grew to protocol 8.0, before the
shared `ovvc-frontend` crate, and before `str0m`, `opus-pure` and the vendored
`libp2p-noise` removed the ring, CMake and pkg-config wall. Porting it is a
re-application of the design onto moved code, not a rebase.

## Why this shape

Three ways to get the branch current were considered.

1. **Rebase the 13 Windows commits onto `main`.** Rejected. Every file the
   branch touches also moved on `main`, including a protocol renumber from
   4.0/14 to 8.0/19, so each commit would stop on conflicts and then need the
   same conceptual edits done again.
2. **Merge `main` into `windows`.** Rejected. It preserves a stale branch head,
   leaves two IPC numbering schemes in the history, and the merge conflict
   resolution is a re-port performed once in a harder place.
3. **Re-port the slice onto a fresh branch off `main`, using `windows` as the
   reference.** Chosen. The transport module transfers almost unchanged, and
   each caller is adapted to the interfaces that exist today.

## Scope

In scope for this round, matching the "branch carries current main and builds
for Windows" option:

- `ovvc-ipc::transport`, the `Endpoint` enum, the Unix and named-pipe
  `Listener`, `Stream`, `connect`, `endpoint_ready` and `remove_endpoint`.
- Endpoint discovery: `default_endpoint`, `DaemonInfo.endpoint` and
  `Welcome.endpoint`, with a protocol major bump.
- Daemon, remote, CLI, TUI and GUI endpoint plumbing, including `--endpoint`
  and `OVVC_ENDPOINT`.
- Windows data directory under `LocalAppData`, machine config under
  `%ProgramData%\ovvc\config.toml`, Unix-only tray and `ksni`, target-split
  eframe features with the DX12 backend.
- Daemon test harness made endpoint-aware so the same process tests can run on
  Windows.
- Full workspace cross-check for `x86_64-pc-windows-msvc`, `--all-targets`,
  plus the Linux regression suite.

Out of scope, and kept as follow-ups in `WINDOWS.local.md`: WASAPI audio, WGC
capture and Media Foundation encoding, a Windows tray in the GUI, DPAPI-wrapped
identity, atomic `daemon.json` replacement, long-path handling, notifications
with an AppUserModelID, packaging, signing and auto-update.

## Anti-goals

- Do not claim the DACL or client-SID check has been exercised at runtime unless
  a Windows process actually ran it. Compiling is not proof.
- Do not let a Windows build fall back silently to a Unix socket, or the
  reverse. An endpoint this build cannot open is an error with a clear message.
- Do not regress the Unix trust model, socket permissions, peer uid check,
  socket removal, or discovery record.
- Do not add CMake, pkg-config or other native build tools. `windows-sys` is the
  only new direct dependency, and version 0.61.2 is already in `Cargo.lock`.

## How it fits together

`Endpoint` is the discovery and wire representation of the transport choice:
`Unix(PathBuf)` on Unix, `NamedPipe(String)` in full `\\.\pipe\name` form on
Windows. It is externally tagged in JSON, which keeps `daemon.json` readable:

```json
{
  "version": "0.1.0",
  "pid": 1234,
  "data_dir": "C:\\Users\\alice\\AppData\\Local\\ovvc",
  "endpoint": { "NamedPipe": "\\\\.\\pipe\\ovvc-1a2b3c4d-5e6f7a8b" },
  "socket": "pipe:\\\\.\\pipe\\ovvc-1a2b3c4d-5e6f7a8b",
  "started_at": 1760000000
}
```

`socket` stays as a display string so logs, the doctor output and the GUI
status line keep reading naturally. `endpoint` is authoritative. A record that
names the other platform's endpoint is ignored, because a data directory can be
copied between machines.

`Welcome.endpoint` replaces `Welcome.socket`. Postcard is not self-describing,
so this is a shape change and the protocol major goes from 8.0 to 9.0, with the
flat counter from 19 to 20. A daemon and client from different majors refuse the
handshake as they already do.

The listener keeps one pending pipe instance ready, sets
`first_pipe_instance(true)` so a second daemon is refused, and applies a
protected DACL granting SYSTEM and the current user SID only. On connect it
reads the client's user SID from the process token and refuses a different
user before the handshake. The Unix path keeps the existing `bind_socket`,
`peer_uid_allowed` and `remove_socket` behaviour behind the same `Listener`.

Frontends resolve an endpoint, not a path: explicit `--endpoint` or
`OVVC_ENDPOINT`, then a configured socket treated as a Unix endpoint, then the
discovery record if it is supported on this platform, then `default_endpoint`.
A daemon spawned by a frontend always receives `--endpoint`.

## Verification

Linux must stay green: workspace tests, the daemon process e2e suites, the GUI
e2e under Xvfb, and the TUI pty suite. Windows is verified by
`cargo check --workspace --all-targets --target x86_64-pc-windows-msvc`. A
runtime proof needs a linker and the Windows SDK libs, which this machine does
not have. `cargo-xwin` is attempted as a development-only tool so the daemon and
CLI can be built and run under Wine; if that is unavailable, the plan states
plainly that the pipe transport is compile-checked only. A real two-machine
Windows test cannot be performed here and stays a hand-off item.
