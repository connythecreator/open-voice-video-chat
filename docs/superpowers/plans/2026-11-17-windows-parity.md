# Windows Parity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Re-port the Windows named-pipe transport and platform support from branch `windows` onto current `main`, so the whole workspace cross-checks for `x86_64-pc-windows-msvc` while the Linux suites stay green.

**Architecture:** Add `ovvc_ipc::transport` with an `Endpoint` enum and a `Listener`/`Stream` pair that hides the Unix socket or Windows named pipe. Move discovery and the handshake onto `Endpoint`, bump the IPC major, then thread the endpoint through the daemon, remote client, CLI, TUI and GUI.

**Tech Stack:** Rust 1.95, edition 2024, tokio 1 with `net` and `io-util`, `windows-sys` 0.61 (already in `Cargo.lock`), postcard, eframe 0.37 with wgpu 30.

**Spec:** `docs/superpowers/specs/2026-11-17-windows-parity-design.md`

**Reference implementation:** branch `windows`, commit `f8bb927`, worktree `../ovvc-win`. Read the relevant file there before adapting it. Do not cherry-pick, because the surrounding code has moved.

## Global Constraints

- Rust 1.95 floor, edition 2024, British spelling in comments and docs.
- No CMake, pkg-config, or other native build tool may become a build requirement. `cargo-xwin` is a development-only aid and must not be referenced by the build.
- The only new direct dependency is `windows-sys = "0.61"`, target-gated to Windows. `0.61.2` is already in `Cargo.lock`.
- `IPC_PROTOCOL` becomes `"9.0"` and `IPC_VERSION` becomes `20`. Document the shape change in `types.rs` the way versions 18 and 19 are documented.
- The `Endpoint` serde representation is the default externally tagged form: `{"Unix": "/path"}` and `{"NamedPipe": "\\\\.\\pipe\\name"}`. Do not rename or flatten it.
- Unix behaviour stays as it is: `bind_socket` permissions, `peer_uid_allowed`, socket removal, `default_socket_path`, and the discovery file.
- The daemon remains the only process that opens redb.
- A build must never silently open the wrong platform's endpoint. Refuse an unsupported endpoint with a message that names both accepted forms, `unix:/path` and `pipe:\\.\pipe\name`.
- Do not write in comments or docs that the Windows DACL or SID check has been verified at runtime unless a Windows process actually ran it in this branch.
- Every task ends with the listed commands passing and a commit.

## Review Focus

- A data directory copied from the other platform, or a stale `daemon.json`, names an endpoint this build cannot open. Discovery must ignore it and fall back to `default_endpoint`. Pinned in Task 4.
- Two daemons start for the same user and data directory. The second must be refused: `first_pipe_instance` on Windows, `bind_socket` on Unix. Unix is covered by the existing e2e suite. Windows is compile-checked and, if Wine is usable, runtime-checked in Task 8.
- A client from another Windows user connects. The DACL denies at open, and the SID check rejects before the handshake. The SDDL and SID-shape logic are unit-tested on every host. Runtime proof is explicitly out of reach here and must be described as such.
- A frontend on Windows is given `--socket` or a configured `socket` path. It must become `Endpoint::Unix` and fail with the unsupported-endpoint message, never silently try to bind or connect a Unix socket. Pinned in Task 6.
- The Unix socket transport regresses: permissions, peer uid check, removal on shutdown, discovery record. Covered by the Linux suites in Task 7 and Task 8.

---

### Task 1: Port the transport module into ovvc-ipc

**Files:**
- Create: `crates/ovvc-ipc/src/transport.rs` (adapt from `../ovvc-win/crates/ovvc-ipc/src/transport.rs`)
- Modify: `Cargo.toml` (workspace dependency)
- Modify: `crates/ovvc-ipc/Cargo.toml`
- Modify: `crates/ovvc-ipc/src/lib.rs`
- Test: unit tests inside `transport.rs`

**Interfaces:**
- Consumes: `crate::server::{bind_socket, peer_uid_allowed, current_uid}` on Unix, unchanged.
- Produces (used by every later task):
  - `pub enum Endpoint { Unix(PathBuf), NamedPipe(String) }` with `Debug`, `Clone`, `PartialEq`, `Eq`, `Hash`, `Serialize`, `Deserialize`.
  - `Endpoint::{named_pipe(impl Into<String>), unix(impl Into<PathBuf>), as_path(&self) -> Option<&Path>, as_pipe_name(&self) -> Option<&str>, label(&self) -> &'static str, is_supported(&self) -> bool}`.
  - `impl Display for Endpoint` producing `unix:/path` or `pipe:\\.\pipe\name`.
  - `impl FromStr for Endpoint`, accepting `unix:`, `pipe:`, a bare `\\.\pipe\` path and a bare path.
  - `impl From<PathBuf>`, `From<&Path>`, `From<&PathBuf>` producing `Endpoint::Unix`.
  - `pub fn default_pipe_name(data_dir: &Path, user_sid: &str) -> String`.
  - `pub fn pipe_sddl(user_sid: &str) -> Option<String>`.
  - `pub struct PeerIdentity { pub allowed: bool, pub detail: String }` with `allowed()` and `detail()`.
  - `pub struct Listener` with `async fn bind(&Endpoint) -> io::Result<Self>` and `async fn accept(&mut self) -> io::Result<(Stream, PeerIdentity)>`.
  - `pub enum Stream` implementing `tokio::io::AsyncRead` and `AsyncWrite`.
  - `pub async fn connect(&Endpoint) -> io::Result<Stream>`.
  - `pub fn endpoint_ready(&Endpoint, Duration) -> bool`.
  - `pub fn remove_endpoint(&Endpoint)`.

- [ ] **Step 1: Copy the reference module and adjust its header**

Copy the reference file, then change the module doc to say the Windows path is compile-checked and, if Task 8 runs, how it was exercised. Do not claim runtime verification here.

- [ ] **Step 2: Add the dependency entries**

In the workspace `Cargo.toml`, add `windows-sys = "0.61"` beside `libc`. In `crates/ovvc-ipc/Cargo.toml`, add the target table from the reference file, with the five `Win32_*` features.

- [ ] **Step 3: Export the module**

In `lib.rs`: `pub mod transport;`, then re-export `Endpoint`, `Listener`, `PeerIdentity`, `Stream`, `connect`, `default_pipe_name`, `endpoint_ready`, `pipe_sddl`, `remove_endpoint`.

- [ ] **Step 4: Add the non-Unix, non-Windows arm**

`Listener::accept` and `Stream` currently have only `cfg(unix)` and `cfg(windows)` arms. Add `#[cfg(not(any(unix, windows)))]` arms that return `io::ErrorKind::Unsupported`, so the module compiles on any target and `is_supported` stays false.

- [ ] **Step 5: Run the transport tests on Linux**

Run: `cargo test -p ovvc-ipc transport`
Expected: the seven reference tests pass, including pipe naming, SDDL, parse, support and postcard/JSON round-trips.

- [ ] **Step 6: Cross-check the crate for Windows**

Run:
```text
CC_x86_64_pc_windows_msvc=clang-cl \
AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib \
cargo check -p ovvc-ipc --target x86_64-pc-windows-msvc
```
Expected: `Finished`. If `windows-sys` or a Win32 symbol is missing, fix the feature list rather than adding another crate.

- [ ] **Step 7: Commit**

```bash
git add Cargo.toml Cargo.lock crates/ovvc-ipc/Cargo.toml crates/ovvc-ipc/src/lib.rs crates/ovvc-ipc/src/transport.rs
git commit -m "Add the local transport abstraction with named pipes"
```

---

### Task 2: Move discovery and the handshake onto Endpoint

**Files:**
- Modify: `crates/ovvc-ipc/src/paths.rs`
- Modify: `crates/ovvc-ipc/src/types.rs`
- Modify: `crates/ovvc-ipc/src/client.rs` (welcome fixtures only)
- Modify: `crates/ovvc-gui/src/fuzz.rs`
- Modify: `crates/ovvc-remote/src/lib.rs` (welcome fixtures only)
- Test: `paths.rs`, `types.rs` unit tests

**Interfaces:**
- Consumes: `Endpoint` from Task 1.
- Produces:
  - `pub fn default_endpoint(data_dir: &Path) -> Endpoint`.
  - `DaemonInfo { version, pid, data_dir, endpoint: Endpoint, socket: String, started_at }`.
  - `Welcome { ..., endpoint: Endpoint }`, replacing `socket: String`.
  - `Welcome::for_daemon(..., data_dir: impl Into<String>, endpoint: Endpoint)`.
  - `IPC_PROTOCOL = "9.0"`, `IPC_VERSION: u16 = 20`.

- [ ] **Step 1: Write the failing discovery tests**

Add to `paths.rs`:
```rust
#[test]
fn default_endpoints_differ_per_data_directory() {
    let one = default_endpoint(Path::new("/home/alice/.local/share/ovvc"));
    let two = default_endpoint(Path::new("/home/alice/other/ovvc"));
    assert_ne!(one, two);
}

#[test]
fn the_discovery_record_carries_a_typed_endpoint() {
    // write a DaemonInfo with Endpoint::Unix("/tmp/ovvc.sock"),
    // read the JSON and assert it contains "\"endpoint\"",
    // then assert the read-back endpoint equals the written one.
}
```
Gate the existing `socket_paths_are_short_and_distinct` test with `#[cfg(unix)]`.

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ovvc-ipc paths::`
Expected: compile error, `default_endpoint` and `endpoint` field not found.

- [ ] **Step 3: Implement the discovery changes**

Port from the reference `paths.rs`. Keep `default_socket_path` and `short_hash` under `#[cfg(unix)]`, and `current_uid` under `#[cfg(unix)]` while removing the `cfg(not(unix))` zero fallback. Change `default_data_dir` to return `dirs.data_local_dir()` on Windows and `dirs.data_dir()` elsewhere, with the comment explaining why the store must not roam. Add `DaemonInfo.endpoint` and keep `socket` as the display string.

- [ ] **Step 4: Implement the handshake change**

In `types.rs`, replace `Welcome.socket: String` with `endpoint: Endpoint`, change `for_daemon`'s last parameter to `endpoint: Endpoint`, set `IPC_PROTOCOL = "9.0"` and `IPC_VERSION = 20`, and add the version-20 paragraph to both doc comments. Change the fencing test to the endpoint shape and assert `protocol_major("8.0") != protocol_major(IPC_PROTOCOL)`.

- [ ] **Step 5: Update every Welcome fixture**

Update the constructors in `ovvc-ipc/src/client.rs` tests, `ovvc-ipc/src/types.rs` tests, `ovvc-gui/src/fuzz.rs` (`Endpoint::Unix("/tmp/fuzz.sock".into())`) and `ovvc-remote/src/lib.rs` test fixtures. In `ovvc-remote`, the fixture that sets `socket: String::new()` on `DaemonStatusDto` stays as it is, because that field remains a display string.

- [ ] **Step 6: Run the crate tests**

Run: `cargo test -p ovvc-ipc`
Expected: pass, including protocol fencing and endpoint round-trips.

- [ ] **Step 7: Commit**

```bash
git add crates/ovvc-ipc/src/paths.rs crates/ovvc-ipc/src/types.rs crates/ovvc-ipc/src/client.rs crates/ovvc-ipc/src/lib.rs crates/ovvc-gui/src/fuzz.rs crates/ovvc-remote/src/lib.rs
git commit -m "Carry a typed endpoint through discovery and the handshake"
```

Note: `lib.rs` must also gate the `default_socket_path` re-export to `#[cfg(unix)]` and export `default_endpoint`.

---

### Task 3: Make DaemonClient transport-agnostic

**Files:**
- Modify: `crates/ovvc-ipc/src/client.rs`
- Test: existing client tests, Unix-gated

**Interfaces:**
- Consumes: `transport::{connect, Endpoint}`.
- Produces:
  - `DaemonClient::new(endpoint: impl Into<Endpoint>)`.
  - `DaemonClient::endpoint(&self) -> &Endpoint`.
  - `DaemonClient::socket(&self) -> Option<&Path>`.
  - `async fn reader_loop<R: AsyncRead + Unpin>(...)`.

- [ ] **Step 1: Change the struct and constructor**

Replace the `socket: PathBuf` field with `endpoint: Endpoint`. `new` keeps the same background-supervisor shape. `socket()` returns `self.endpoint.as_path()`.

- [ ] **Step 2: Replace the stream and split**

In `connect_once`, use `transport::connect(endpoint).await`, and `tokio::io::split(stream)`. Change `reader_loop` to the generic form.

- [ ] **Step 3: Gate the Unix tests**

Change `#[cfg(test)]` to `#[cfg(all(test, unix))]` on the module, because the tests bind a real Unix socket. The transport module already carries the cross-platform tests.

- [ ] **Step 4: Run Linux and Windows checks**

Run: `cargo test -p ovvc-ipc` and
```text
CC_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib \
cargo check -p ovvc-ipc --all-targets --target x86_64-pc-windows-msvc
```
Expected: both pass.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-ipc/src/client.rs
git commit -m "Connect the IPC client through the transport layer"
```

---

### Task 4: Move the daemon onto Listener and Endpoint

**Files:**
- Modify: `crates/ovvc-daemon/src/main.rs`
- Modify: `crates/ovvc-daemon/src/daemon.rs`
- Modify: `crates/ovvc-daemon/src/tray.rs`
- Modify: `crates/ovvc-daemon/Cargo.toml`
- Modify: `crates/ovvc-daemon/tests/support/mod.rs`
- Modify: daemon tests that use socket paths
- Test: `crates/ovvc-daemon/tests/e2e.rs`, `tests/config_e2e.rs`, unit tests in `daemon.rs`

**Interfaces:**
- Consumes: `Listener`, `Stream`, `PeerIdentity`, `Endpoint`, `default_endpoint`, `remove_endpoint`, `endpoint_ready` from Tasks 1 to 3.
- Produces:
  - Daemon CLI flag `--endpoint` / `OVVC_ENDPOINT`.
  - `Daemon { endpoint: Endpoint, .. }`.
  - `Daemon::new(client, config, data_dir, endpoint, shutdown, audio_test_tone_hz)`.
  - `DaemonStatusDto.socket` remains `endpoint.to_string()`.
  - `DaemonProcess::endpoint(&self) -> &Endpoint` in the test harness, with `socket()` kept under `#[cfg(unix)]`.

- [ ] **Step 1: Adapt the daemon startup path**

Port the reference `main.rs` changes onto main's current startup, keeping main's `daemon.report`, `daemon.log_only`, `daemon_log`, notifications, settings and capacity modules untouched. Specifically:
- remove the `#[cfg(unix)]` walls around `load_config`, `main`, `run`, `accept_loop`, `serve_connection`, `reject_handshake` and `make_welcome`;
- add the `--endpoint` argument and resolve `endpoint` as: explicit flag, then configured `socket` as `Endpoint::Unix`, then `default_endpoint`;
- bind with `Listener::bind(&endpoint)`;
- replace `remove_socket` with `remove_endpoint`;
- write `endpoint` into the discovery record and `endpoint.to_string()` into the status DTO;
- pass `endpoint` to `Daemon::new` and `tray::start`.

- [ ] **Step 2: Make the accept path transport-neutral**

`accept_loop` takes `mut listener: Listener`, receives `(stream, peer)`, and spawns `serve_connection` only when `peer.allowed()`. A refusal reports `ErrorClass::Security` with `peer.detail()`. `serve_connection` takes `Stream` and uses `tokio::io::split`. `reject_handshake` becomes generic over `W: AsyncWrite + Unpin`.

- [ ] **Step 3: Handle Windows shutdown**

Remove the outer `#[cfg(unix)]` from `wait_for_shutdown`. Keep the Unix signal branch. On Windows, loop over `shutdown.changed()` and `tokio::signal::ctrl_c()`, as in the reference file.

- [ ] **Step 4: Make the tray Unix-only**

In `tray.rs`, change `#[cfg(feature = "tray")]` on `mod enabled` and its re-export to `#[cfg(all(feature = "tray", unix))]`. Add a fallback for `any(not(feature = "tray"), not(unix))` that logs `system tray unavailable on this platform in this build` and returns `None`. In `Cargo.toml`, move `ksni` to `[target.'cfg(unix)'.dependencies]`, still optional.

- [ ] **Step 5: Make the process harness endpoint-aware**

In `tests/support/mod.rs`, store `endpoint: Endpoint`. On Unix the endpoint is `Endpoint::Unix(root.run.join("daemon.sock"))`; on Windows derive a stable test pipe name from the temporary root with `default_pipe_name` and a fixed SID-shaped string. `wait_ready` and the readiness checks use `endpoint_ready`. `pass_paths` passes `--socket` on Unix and `--endpoint` on Windows. Add `endpoint()`, keep `socket()` under `#[cfg(unix)]`.

Then update each test that calls `DaemonClient::new(daemon.socket())` to `DaemonClient::new(daemon.endpoint())`, and gate tests that assert Unix-specific facts (socket file removed, stale socket replaced, socket path existence) with `#[cfg(unix)]` and a comment naming the Windows equivalent as a follow-up. Do not delete those tests on Unix. Files using `daemon.socket().display()` in diagnostic messages switch to `daemon.endpoint()`.

- [ ] **Step 6: Update Daemon unit-test constructors**

Replace the socket argument in `daemon.rs` tests with `Endpoint::Unix(dir.join("daemon.sock"))`, and any other `Daemon::new` caller.

- [ ] **Step 7: Run the daemon tests on Linux**

Run:
```text
cargo test -p ovvc-daemon --test e2e -- --test-threads=1
cargo test -p ovvc-daemon --test config_e2e -- --test-threads=1
cargo test -p ovvc-daemon --lib
```
Expected: pass, with the same test count as before apart from any tests explicitly Unix-gated.

- [ ] **Step 8: Cross-check the daemon for Windows**

Run:
```text
CC_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib \
cargo check -p ovvc-daemon --all-targets --target x86_64-pc-windows-msvc
```
Expected: `Finished`.

- [ ] **Step 9: Commit**

```bash
git add Cargo.lock crates/ovvc-daemon
git commit -m "Run the daemon over the local transport on Windows"
```

---

### Task 5: Move ovvc-remote onto endpoint discovery

**Files:**
- Modify: `crates/ovvc-remote/src/lib.rs`
- Test: existing remote tests and daemon `remote_facade` test

**Interfaces:**
- Consumes: `Endpoint`, `default_endpoint`, `endpoint_ready`, `DaemonClient::new(Endpoint)`.
- Produces:
  - `ConnectOptions { endpoint: Option<Endpoint>, socket: Option<PathBuf>, .. }`, with `endpoint` winning.
  - `pub fn resolve_endpoint(data_dir: &Path) -> Endpoint`, filtering a discovery record through `Endpoint::is_supported`.
  - `RemoteClient::endpoint(&self) -> &Endpoint`.
  - `RemoteClient::socket(&self) -> &Path`, `#[cfg(unix)]`.
  - `pub fn resolve_socket_path(data_dir: &Path) -> PathBuf` kept for Unix callers.

- [ ] **Step 1: Add the failing discovery test**

Add a unit test that writes a `daemon.json` whose `endpoint` is `Endpoint::NamedPipe(...)` and asserts that `resolve_endpoint` on Unix returns the platform default instead, because the record is unsupported. Add the reverse only if a Windows test target can run; otherwise assert the filter through `Endpoint::is_supported` directly.

- [ ] **Step 2: Implement the options and resolution**

Port from the reference `ovvc-remote/src/lib.rs`: `endpoint` field and default, endpoint-first resolution, `endpoint_ready` instead of `socket_ready`, `--endpoint` in `spawn_daemon`, `endpoint()` accessor, Unix-gated `socket()`.

- [ ] **Step 3: Keep the Unix compatibility surface**

Keep `resolve_socket_path` for CLI, TUI and GUI callers that have not moved yet. It stays the record-then-default path and is gated `#[cfg(unix)]` only if a caller on Windows would otherwise use it. Prefer moving those callers in Task 6 and leaving the function available on Unix.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p ovvc-remote` and `cargo test -p ovvc-daemon --test remote_facade -- --test-threads=1`.
Expected: pass.

- [ ] **Step 5: Cross-check for Windows**

Run: `CC_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib cargo check -p ovvc-remote --all-targets --target x86_64-pc-windows-msvc`
Expected: `Finished`.

- [ ] **Step 6: Commit**

```bash
git add crates/ovvc-remote/src/lib.rs
git commit -m "Resolve and spawn the daemon by endpoint"
```

---

### Task 6: Move the frontends and platform paths onto endpoints

**Files:**
- Modify: `crates/ovvc-cli/src/main.rs`
- Modify: `crates/ovvc-tui/src/main.rs`
- Modify: `crates/ovvc-gui/src/main.rs`
- Modify: `crates/ovvc-gui/src/app.rs`
- Modify: `crates/ovvc-gui/src/bridge.rs`
- Modify: `crates/ovvc-gui/Cargo.toml`
- Modify: `crates/ovvc-config/src/load.rs`
- Modify: `Cargo.toml` (eframe and wgpu)
- Test: CLI, TUI and GUI tests, config tests

**Interfaces:**
- Consumes: `Endpoint`, `default_endpoint`, `endpoint_ready`, `resolve_endpoint`, `ConnectOptions.endpoint`.
- Produces:
  - CLI `Session::connect` uses `endpoint: resolve_endpoint(...)`; `doctor` reports an endpoint check, including a named-pipe branch.
  - TUI `--endpoint` / `OVVC_ENDPOINT`, `resolve_endpoint`, and `ConnectOptions.endpoint`.
  - GUI `--endpoint` / `OVVC_ENDPOINT`, `App::new(..., Endpoint, ...)`, `Bridge::start(impl Into<Endpoint>, ...)`, `spawn_daemon(..., &Endpoint, ...)` with `EXE_SUFFIX`.
  - `ovvc_config::system_config_path() -> PathBuf` and `program_data_config_path(&Path) -> PathBuf`.

- [ ] **Step 1: Write the failing config test**

Add to `load.rs`:
```rust
#[test]
fn the_windows_system_config_path_is_under_program_data() {
    assert_eq!(
        program_data_config_path(Path::new(r"C:\ProgramData")),
        PathBuf::from(r"C:\ProgramData").join("ovvc").join("config.toml")
    );
}
```

- [ ] **Step 2: Implement the config path**

Add `system_config_path` and `program_data_config_path` exactly as in the reference, and use `system_config_path()` as the default in `ConfigPaths::discover`. Keep `OVVC_SYSTEM_CONFIG` and `OVVC_SYSTEM_CONFIG_DIR` winning.

- [ ] **Step 3: Move the CLI**

Replace `ProjectDirs` with `ovvc_ipc::default_data_dir()` in `resolve_data_dir` and `doctor`. Replace the socket resolution used by `Session::new`, `doctor` and the status output with an endpoint resolution: configured `socket` as `Endpoint::Unix`, else `resolve_endpoint(data_dir)`. Pass `endpoint` in `ConnectOptions`. In `doctor`, add the named-pipe branch from the reference and word the unsupported case as `no socket or pipe endpoint could be determined`.

- [ ] **Step 4: Move the TUI**

Add `--endpoint` and `OVVC_ENDPOINT` to the CLI, resolve the endpoint once, use `endpoint_ready` for readiness, print `endpoint=` in `--print-paths`, and pass `ConnectOptions.endpoint`. Reject an unsupported endpoint with the message naming both accepted forms.

- [ ] **Step 5: Move the GUI**

Port the reference `main.rs`, `app.rs` and `bridge.rs` changes. Keep the existing `--print-paths` output but print both `socket=` (Unix display, `-` on Windows) and `endpoint=`. Keep the sibling-binary lookup, now with `std::env::consts::EXE_SUFFIX`.

- [ ] **Step 6: Split the renderer features by target**

In the workspace `Cargo.toml`, change eframe to `features = ["default_fonts", "wgpu"]` and add `wgpu = { version = "30", default-features = false, features = ["std", "wgsl", "dx12"] }`. In `ovvc-gui/Cargo.toml`, add `dep:wgpu` to the `desktop` feature, add `[target.'cfg(target_os = "linux")'.dependencies] eframe = { workspace = true, optional = true, features = ["x11", "wayland"] }` and `[target.'cfg(windows)'.dependencies] eframe = { workspace = true, optional = true } wgpu = { workspace = true, optional = true }`.

- [ ] **Step 7: Run the frontend and config tests**

Run:
```text
cargo test -p ovvc-config
cargo test -p ovvc-cli
cargo test -p ovvc-tui
cargo test -p ovvc-gui --features desktop
```
Expected: pass.

- [ ] **Step 8: Cross-check the frontends for Windows**

Run:
```text
CC_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib \
cargo check -p ovvc-cli -p ovvc-tui -p ovvc-gui --all-targets --target x86_64-pc-windows-msvc
```
Expected: `Finished`.

- [ ] **Step 9: Commit**

```bash
git add Cargo.toml Cargo.lock crates/ovvc-cli crates/ovvc-tui crates/ovvc-gui crates/ovvc-config
git commit -m "Attach every frontend through an endpoint"
```

---

### Task 7: Clear the whole-workspace Windows gate

**Files:**
- Modify: any crate that still fails the cross-check
- Test: whole workspace

**Interfaces:**
- Consumes: everything above.
- Produces: a clean `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc`.

- [ ] **Step 1: Run the full gate**

Run:
```text
CC_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=/usr/lib/llvm-21/bin/llvm-lib \
cargo check --workspace --all-targets --target x86_64-pc-windows-msvc 2>&1 | tee /tmp/ovvc-win-check.log
```
Expected: `Finished` with no `error`.

- [ ] **Step 2: Fix each remaining failure at its source**

Typical leftovers are test modules that use `std::os::unix` or DBus. Gate only genuinely Unix-only tests with `#[cfg(unix)]` and a comment naming the Windows follow-up. Do not gate library code that can be made portable.

- [ ] **Step 3: Re-run until clean**

Repeat Step 1. Record the command and result for Task 8.

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "Clear the Windows cross-check for the whole workspace"
```

---

### Task 8: Verify, and record what was and was not proven

**Files:**
- Modify: `WINDOWS.local.md` at the worktree root (ignored, not committed)
- Modify: `README.md` and `docs/ROADMAP.md` platform claims if they are now false

**Interfaces:**
- Consumes: every task above.
- Produces: verification evidence and an honest Windows status note.

- [ ] **Step 1: Run the Linux regression suite**

Run, in this order, stopping at the first failure:
```text
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --lib
cargo test -p ovvc-daemon --test e2e -- --test-threads=1
cargo test -p ovvc-daemon --test config_e2e -- --test-threads=1
cargo test -p ovvc-daemon --test feature_wiring -- --test-threads=1
cargo test -p ovvc-daemon --test remote_facade -- --test-threads=1
cargo test -p ovvc-daemon --test gui_e2e -- --test-threads=1   # needs a display or Xvfb
```
Use `scripts/e2e-gui-xvfb.sh` for the GUI run if there is no display. Expected: all pass.

- [ ] **Step 2: Re-run the Windows gate**

Run the Task 7 command fresh and save the tail of the output. Expected: `Finished`.

- [ ] **Step 3: Attempt a real Windows runtime check under Wine**

This is optional and must not modify the build. Try, in order:
```text
cargo install cargo-xwin --locked
cargo xwin build -p ovvc-cli -p ovvc-daemon --target x86_64-pc-windows-msvc
```
If the install or build fails for lack of network or SDK, stop and record the exact error. Do not substitute a cross-check for a runtime claim.

If an `.exe` is produced:
```text
wine target/x86_64-pc-windows-msvc/debug/ovvc-daemon.exe --data-dir /tmp/ovvc-win-test --endpoint pipe:\\\\.\\pipe\\ovvc-wine-test
wine target/x86_64-pc-windows-msvc/debug/ovvc-cli.exe --data-dir /tmp/ovvc-win-test doctor
```
Expected: the daemon binds a pipe, the CLI attaches and reports the daemon reachable, and shutting the daemon down leaves no pipe. If either fails, record the failure and treat the transport as compile-checked only.

- [ ] **Step 4: Write the status note**

Update `WINDOWS.local.md` with: what this port covers, the exact commands that passed, the Wine result, and the remaining gaps (WASAPI, WGC, tray, DPAPI, atomic replace, long paths, notifications, packaging, two-machine test). Explicitly state whether the DACL and SID check have run.

- [ ] **Step 5: Correct stale docs**

If `README.md` or `docs/ROADMAP.md` still say Windows lives only in a separate fork, update those lines to name the `windows-parity` branch and the current limits. Do not claim more than the verification proves.

- [ ] **Step 6: Commit**

```bash
git add README.md docs/ROADMAP.md
git commit -m "Record the Windows transport status"
```

---

### Task 9: Review and integration hand-off

**Files:** none modified unless review finds defects.

- [ ] **Step 1: Run the code review**

Use the `code-review` skill on the branch diff against `main`, at `high` effort. Fix confirmed findings with tests.

- [ ] **Step 2: Re-run Tasks 7 and 8 Step 1 after any fix.**

- [ ] **Step 3: Hand off**

Report the branch, the commit list, the passing commands, the unproven items, and ask whether to merge into `main` or keep the branch for a Windows host to test. Do not merge without that answer.
