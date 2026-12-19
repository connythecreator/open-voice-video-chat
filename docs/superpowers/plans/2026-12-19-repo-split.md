# Repository Split and Server Scaffolding Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Split `ovvc` into four repositories with a shared `ovvc-utils` foundation, then stand up the `ovvc-server` guild host and the standalone `ovvc-sdk` against it.

**Architecture:** Move every UI-free, device-free crate into `ovvc-utils` with its history. The three consumers use path dependencies over a fixed sibling checkout. The server is a headless multi-guild node built from `ovvc-net::node` and `ovvc-store`, plus the existing relay. The SDK keeps its current crate and gains a daemon-discovery path for its E2E suite.

**Tech Stack:** Rust 1.95, edition 2024, resolver 3, tokio, libp2p 0.56, redb, clap, toml, serde, GPLv3.

**Spec:** `docs/superpowers/specs/2026-12-19-repo-split-design.md`

## Global Constraints

- Licence is GPLv3 on all code: `license = "GPL-3.0-or-later"` and a GPLv3 `LICENSE` in every repo.
- Rust floor 1.95, edition 2024, resolver 3 in every workspace.
- No CMake, pkg-config or host probing. Keep the `libp2p-noise` and `str0m-rust-crypto` vendored patches.
- Every repo keeps a Windows MSVC check green.
- `publish = false` on every crate.
- Sibling layout is fixed: `OVVC/{ovvc,ovvc-utils,ovvc-server,ovvc-sdk}`. Paths from a crate at `crates/<crate>` to a sibling repo are `../../../ovvc-utils/crates/<crate>`. Paths in a workspace root manifest are `../ovvc-utils/crates/<crate>`.
- The server never calls `adopt_roster`. Only the founder signs the marker.
- The server never runs a guild without `roster_established == true`.
- No new wire operation is added for the server.
- Commit at the end of every task.

## Review Focus

- A hosted guild directory without the `RosterAdopted` marker must refuse to start, never fall back to unauthenticated mode. Tested in Task 9.
- A failed bundle import must leave no partial guild directory behind. Tested in Task 10.
- A bundle that does not name the server must be refused with the server author id in the message. Tested in Task 10.
- Two hosted guilds with the default listen config must not collide on a port. Tested in Task 9.
- A per-repo version-pin check must fail when its own constants move, and must not silently pass when a root is missing. Tested in Task 7.

---

## File Structure

```
OVVC/
  ovvc/                     existing repo
    Cargo.toml              members shrink, workspace deps point at ../ovvc-utils
    crates/                 retained: client, daemon, cli, tui, gui, frontend,
                            theme, plugin, audio, rtc, video, irc
    fuzz/Cargo.toml         paths and [patch] point at ../ovvc-utils
    scripts/                server steps removed, pins script extended
    docs/                   architecture, packaging and pins updated
  ovvc-utils/               new workspace
    Cargo.toml
    vendor/libp2p-noise/
    vendor/str0m-rust-crypto/
    crates/ovvc-{core,erasure,crypto,config,store,nat,media,control,ipc,client-api,remote,net}
  ovvc-server/              new workspace
    Cargo.toml
    crates/ovvc-server/     binary: CLI, signals, wiring
    crates/ovvc-server-core/
      src/lib.rs
      src/config.rs
      src/relay.rs
      src/host.rs
      src/bundle.rs
      src/import.rs
  ovvc-sdk/                 new workspace
    Cargo.toml
    crates/ovvc-sdk/        moved unchanged apart from discovery and paths
```

---

## Phase 0: Licence

### Task 1: Set GPLv3 in the ovvc workspace

**Files:**
- Modify: `ovvc/Cargo.toml`
- Verify: `ovvc/LICENSE`

**Interfaces:**
- Consumes: nothing.
- Produces: `license = "GPL-3.0-or-later"` in `[workspace.package]`, inherited by every crate that uses `license.workspace = true`.

- [ ] **Step 1: Confirm the root licence text**

Run: `head -2 LICENSE`
Expected: `GNU GENERAL PUBLIC LICENSE` and `Version 3, 29 June 2007`.

- [ ] **Step 2: Change the workspace licence**

In `ovvc/Cargo.toml`, under `[workspace.package]`:

```toml
license = "GPL-3.0-or-later"
```

- [ ] **Step 3: Verify every member inherits it**

Run:
```sh
cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[] | "\(.name) \(.license)"' | sort -u
```
Expected: every `ovvc-*` package reports `GPL-3.0-or-later`, and the vendored packages keep their own MIT licences.

- [ ] **Step 4: Check the workspace still builds**

Run: `cargo check --workspace --all-targets`
Expected: success.

- [ ] **Step 5: Commit**

```sh
git add Cargo.toml Cargo.lock LICENSE
git commit -m "licence: move the workspace to GPL-3.0-or-later"
```

---

## Phase 1: ovvc-utils

### Task 2: Create the ovvc-utils repository and move the foundation crates

**Files:**
- Create: `ovvc-utils/Cargo.toml`, `ovvc-utils/README.md`, `ovvc-utils/.gitignore`, `ovvc-utils/LICENSE`
- Move: `crates/ovvc-core`, `crates/ovvc-erasure`, `crates/ovvc-crypto`, `crates/ovvc-config`, `crates/ovvc-store`, `crates/ovvc-nat`, `crates/ovvc-media`, `crates/ovvc-control`, `crates/ovvc-ipc`, `crates/ovvc-client-api`, `crates/ovvc-remote`, `crates/ovvc-net`
- Move: `vendor/libp2p-noise`, `vendor/str0m-rust-crypto`

**Interfaces:**
- Consumes: nothing.
- Produces: an `ovvc-utils` workspace whose crate names and public APIs are byte-identical to today's. Later tasks depend only on the paths and the existing APIs.

- [ ] **Step 1: Extract the crates with history**

From the `OVVC` parent directory:

```sh
git clone --no-local ovvc /tmp/ovvc-utils-extract
cd /tmp/ovvc-utils-extract
git filter-repo --force \
  --path crates/ovvc-core --path crates/ovvc-erasure \
  --path crates/ovvc-crypto --path crates/ovvc-config \
  --path crates/ovvc-store --path crates/ovvc-nat \
  --path crates/ovvc-media --path crates/ovvc-control \
  --path crates/ovvc-ipc --path crates/ovvc-client-api \
  --path crates/ovvc-remote --path crates/ovvc-net \
  --path vendor
```

If `git filter-repo` is not installed, copy the trees instead and record "history carried over from `open-voice-video-chat` at <commit>" in the new README.

- [ ] **Step 2: Create the repository and move the trees**

```sh
mkdir -p ovvc-utils
cp -a /tmp/ovvc-utils-extract/crates ovvc-utils/
cp -a /tmp/ovvc-utils-extract/vendor ovvc-utils/
cp ovvc/LICENSE ovvc-utils/LICENSE
```

- [ ] **Step 3: Write `ovvc-utils/Cargo.toml`**

Use this shape. The `[workspace.dependencies]` values are copied verbatim from the current `ovvc/Cargo.toml`.

```toml
[workspace]
resolver = "3"
members = [
    "crates/ovvc-core",
    "crates/ovvc-erasure",
    "crates/ovvc-crypto",
    "crates/ovvc-config",
    "crates/ovvc-store",
    "crates/ovvc-nat",
    "crates/ovvc-media",
    "crates/ovvc-control",
    "crates/ovvc-ipc",
    "crates/ovvc-client-api",
    "crates/ovvc-remote",
    "crates/ovvc-net",
]

[workspace.package]
version = "0.1.0"
edition = "2024"
license = "GPL-3.0-or-later"
rust-version = "1.95"
readme = "README.md"
keywords = ["chat", "p2p", "libp2p", "voice", "serverless"]
categories = ["network-programming", "cryptography", "multimedia::audio"]
publish = false

[workspace.dependencies]
anyhow = "1"
base64 = "0.22"
blake3 = { version = "1", features = ["pure"] }
chacha20poly1305 = "0.10"
directories = "6"
ed25519-dalek = { version = "2", features = ["rand_core"] }
flate2 = "1"
hex = "0.4"
libc = "0.2"
ml-dsa = { version = "=0.1.3", default-features = false, features = ["alloc", "getrandom", "zeroize"] }
postcard = { version = "1", features = ["alloc"] }
rand = "0.8"
redb = "4.4"
reed-solomon-erasure = "6.0.0"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
subtle = "2"
tempfile = "3"
thiserror = "2"
time = { version = "0.3", features = ["formatting", "macros"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "sync", "time", "net", "io-util", "signal", "process", "fs"] }
toml = "1"
windows-sys = "0.61"
x-wing = { version = "=0.1.1", features = ["getrandom", "zeroize"] }
zeroize = "1"

[patch.crates-io]
libp2p-noise = { path = "vendor/libp2p-noise" }
str0m-rust-crypto = { path = "vendor/str0m-rust-crypto" }

[profile.dev.package.ed25519-dalek]
opt-level = 3
[profile.dev.package.curve25519-dalek]
opt-level = 3
[profile.dev.package.sha2]
opt-level = 3
[profile.dev.package.blake3]
opt-level = 3
```

`ovvc-net` also carries direct non-workspace dependencies (`libp2p`, `futures`); leave its manifest as it is. `ovvc-client-api` carries `libp2p-identity` and `multiaddr`; leave those too.

- [ ] **Step 4: Write the README and .gitignore**

`ovvc-utils/README.md` states: this is the foundation workspace for ovvc, it contains no UI and no device code, and the sibling checkout layout is required. `.gitignore` carries `/target`, `/target-*`, `*.local.md`, `/research/`.

- [ ] **Step 5: Build and test the new workspace**

```sh
cd ovvc-utils
cargo check --workspace --all-targets
cargo test --workspace
```
Expected: both succeed. Fix only manifest mechanics, never crate code.

- [ ] **Step 6: Confirm there is no edge back into ovvc**

Run: `cargo metadata --no-deps --format-version 1 | jq -r '.packages[].dependencies[] | select(.path != null) | .path' | grep -v ovvc-utils`
Expected: no output.

- [ ] **Step 7: Windows check**

Run `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc` on the win10-dev guest, or follow the `windows-rust-dev` skill.
Expected: success. `ovvc-ipc`'s `windows-sys` path and `ovvc-store`'s file modes are the two to watch.

- [ ] **Step 8: Initialise git and commit**

```sh
cd ovvc-utils
git init -b main
git add -A
git commit -m "foundation: move the shared crates out of open-voice-video-chat"
```

---

## Phase 2: Server and SDK repositories

### Task 3: Create the ovvc-server repository with the relay moved into a library

**Files:**
- Create: `ovvc-server/Cargo.toml`, `ovvc-server/README.md`, `ovvc-server/.gitignore`, `ovvc-server/LICENSE`
- Create: `ovvc-server/crates/ovvc-server/Cargo.toml`, `ovvc-server/crates/ovvc-server/src/main.rs`
- Create: `ovvc-server/crates/ovvc-server-core/Cargo.toml`, `ovvc-server/crates/ovvc-server-core/src/lib.rs`, `ovvc-server/crates/ovvc-server-core/src/relay.rs`
- Move: `ovvc/crates/ovvc-server/tests/cli.rs` to `ovvc-server/crates/ovvc-server/tests/cli.rs`
- Move: `ovvc/crates/ovvc-server/tests/run.rs` to `ovvc-server/crates/ovvc-server/tests/run.rs`

**Interfaces:**
- Consumes: `ovvc_net::transport_identity(seed) -> anyhow::Result<(Keypair, PeerId)>` and `ovvc_net::IDENTIFY_PROTOCOL` from Task 2.
- Produces:
  ```rust
  // ovvc-server-core::relay
  pub async fn run_relay(
      identity_seed: [u8; 32],
      listen: Vec<String>,
      shutdown: tokio::sync::watch::Receiver<bool>,
  ) -> anyhow::Result<()>;
  ```

- [ ] **Step 1: Create the workspace and move the source**

```sh
mkdir -p ovvc-server/crates
cp -a ovvc/crates/ovvc-server ovvc-server/crates/ovvc-server
cp ovvc/LICENSE ovvc-server/LICENSE
rm -rf ovvc-server/crates/ovvc-server/target
```

- [ ] **Step 2: Write `ovvc-server/Cargo.toml`**

```toml
[workspace]
resolver = "3"
members = ["crates/ovvc-server", "crates/ovvc-server-core"]

[workspace.package]
version = "0.1.0"
edition = "2024"
license = "GPL-3.0-or-later"
rust-version = "1.95"
readme = "README.md"
publish = false

[workspace.dependencies]
anyhow = "1"
blake3 = { version = "1", features = ["pure"] }
clap = { version = "4", features = ["derive", "env"] }
directories = "6"
hex = "0.4"
libp2p = { version = "0.56", features = ["tokio", "tcp", "noise", "yamux", "identify", "ping", "relay", "macros", "ed25519"] }
serde = { version = "1", features = ["derive"] }
thiserror = "2"
toml = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal", "sync", "time", "net"] }
ovvc-core = { path = "../ovvc-utils/crates/ovvc-core" }
ovvc-crypto = { path = "../ovvc-utils/crates/ovvc-crypto" }
ovvc-erasure = { path = "../ovvc-utils/crates/ovvc-erasure" }
ovvc-store = { path = "../ovvc-utils/crates/ovvc-store" }
ovvc-net = { path = "../ovvc-utils/crates/ovvc-net" }
ovvc-control = { path = "../ovvc-utils/crates/ovvc-control" }
```

`ovvc-server-core/Cargo.toml` uses `workspace = true` for those seven plus `blake3`, `hex`, `libp2p`, `serde`, `thiserror` and `toml`.

Rewrite the moved `crates/ovvc-server/Cargo.toml` so its dependencies are `anyhow.workspace = true`, `clap.workspace = true`, `directories.workspace = true`, `ovvc-core.workspace = true`, `ovvc-server-core = { path = "../ovvc-server-core" }`, `tokio.workspace = true`. Under `[dev-dependencies]`, use `workspace = true` for `blake3`, `hex`, `libp2p`, `ovvc-core`, `ovvc-erasure`, `ovvc-store` and `tempfile`, because the host and bundle tests build their own stores.

- [ ] **Step 3: Move the relay loop into `relay.rs`**

Take the swarm construction and event loop out of `src/main.rs` unchanged, with two edits: accept `shutdown: watch::Receiver<bool>` and replace `tokio::signal::ctrl_c()` with `shutdown.changed()`. Keep every `println!` line the tests assert on.

- [ ] **Step 4: Keep the binary surface unchanged for this task**

`src/main.rs` keeps `--listen` and `--identity`, builds a `watch` channel, spawns `run_relay`, and sends `true` on ctrl_c. This keeps the moved tests green before Task 8 restructures the CLI.

- [ ] **Step 5: Run the moved tests**

```sh
cd ovvc-server
cargo test -p ovvc-server --test cli --test run
```
Expected: both pass, including the SIGINT shutdown line.

- [ ] **Step 6: Windows check**

Run `cargo check --workspace --all-targets --target x86_64-pc-windows-msvc` on the win10-dev guest, or follow the `windows-rust-dev` skill.
Expected: success.

- [ ] **Step 7: Commit**

```sh
cd ovvc-server
git init -b main
git add -A
git commit -m "server: move the relay into a library crate"
```

### Task 4: Create the ovvc-sdk repository and add daemon discovery

**Files:**
- Create: `ovvc-sdk/Cargo.toml`, `ovvc-sdk/README.md`, `ovvc-sdk/.gitignore`, `ovvc-sdk/LICENSE`
- Move: `ovvc/crates/ovvc-sdk` to `ovvc-sdk/crates/ovvc-sdk`
- Modify: `ovvc-sdk/crates/ovvc-sdk/Cargo.toml`
- Modify: `ovvc-sdk/crates/ovvc-sdk/tests/daemon_e2e.rs`

**Interfaces:**
- Consumes: `ovvc-core`, `ovvc-control`, `ovvc-ipc`, `ovvc-remote` from Task 2.
- Produces: the SDK's public API unchanged. The test-only discovery order is `OVVC_DAEMON_BIN`, then `PATH`, then `OVVC_DAEMON_SRC`, then the existing sibling lookup.

- [ ] **Step 1: Move the crate and write the workspace**

```sh
mkdir -p ovvc-sdk/crates
cp -a ovvc/crates/ovvc-sdk ovvc-sdk/crates/ovvc-sdk
cp ovvc/LICENSE ovvc-sdk/LICENSE
```

`ovvc-sdk/Cargo.toml`:

```toml
[workspace]
resolver = "3"
members = ["crates/ovvc-sdk"]

[workspace.package]
version = "0.1.0"
edition = "2024"
license = "GPL-3.0-or-later"
rust-version = "1.95"
publish = false

[workspace.dependencies]
tokio = "1"
tempfile = "3"
ovvc-control = { path = "../ovvc-utils/crates/ovvc-control" }
ovvc-core = { path = "../ovvc-utils/crates/ovvc-core" }
ovvc-ipc = { path = "../ovvc-utils/crates/ovvc-ipc" }
ovvc-remote = { path = "../ovvc-utils/crates/ovvc-remote" }
```

Change the crate manifest's four `path = "../ovvc-*"` lines to `.workspace = true`.

- [ ] **Step 2: Write the failing discovery test**

Add to `tests/daemon_e2e.rs`, above the existing helper:

```rust
#[test]
fn daemon_binary_honours_ovvc_daemon_bin() {
    let dir = tempfile::tempdir().expect("temp dir");
    let fake = dir.path().join("ovvc-daemon");
    std::fs::write(&fake, b"#!/bin/sh\n").expect("write fake");
    // SAFETY: this test does not run in parallel with other env readers.
    unsafe { std::env::set_var("OVVC_DAEMON_BIN", &fake) };
    assert_eq!(daemon_binary(), fake);
    unsafe { std::env::remove_var("OVVC_DAEMON_BIN") };
}
```

- [ ] **Step 3: Run it to see it fail**

Run: `cd ovvc-sdk && cargo test --test daemon_e2e daemon_binary_honours -- --nocapture`
Expected: FAIL, because the variable is ignored.

- [ ] **Step 4: Implement the discovery order**

At the top of `daemon_binary()`:

```rust
if let Some(path) = std::env::var_os("OVVC_DAEMON_BIN") {
    return PathBuf::from(path);
}
if let Some(path) = find_on_path("ovvc-daemon") {
    return path;
}
if let Some(src) = std::env::var_os("OVVC_DAEMON_SRC") {
    let src = PathBuf::from(src);
    let status = Command::new(env!("CARGO"))
        .args(["build", "-p", "ovvc-daemon", "--bin", "ovvc-daemon"])
        .current_dir(&src)
        .status()
        .expect("run cargo in OVVC_DAEMON_SRC");
    assert!(status.success(), "could not build ovvc-daemon in {}", src.display());
    return src.join("target/debug/ovvc-daemon");
}
```

`find_on_path` walks `PATH` for `ovvc-daemon` with `std::env::consts::EXE_SUFFIX`. Keep the existing sibling lookup and the `cargo build -p ovvc-daemon` fallback after these.

- [ ] **Step 5: Run the unit tests**

```sh
cd ovvc-sdk
cargo test --lib
cargo test --test daemon_e2e daemon_binary_honours
```
Expected: PASS.

- [ ] **Step 6: Run the real E2E against the sibling checkout**

```sh
cd ovvc-sdk
OVVC_DAEMON_SRC=../ovvc cargo test --test daemon_e2e -- --test-threads=1
```
Expected: PASS against a real daemon process.

- [ ] **Step 7: Commit**

```sh
cd ovvc-sdk
git init -b main
git add -A
git commit -m "sdk: split into its own repository and discover the daemon"
```

---

## Phase 3: Switch ovvc to the foundation

### Task 5: Repoint ovvc and remove the moved crates

**Files:**
- Modify: `ovvc/Cargo.toml` (members, workspace dependencies, patch table)
- Modify: `ovvc/crates/ovvc-audio/Cargo.toml`
- Modify: `ovvc/crates/ovvc-cli/Cargo.toml`
- Modify: `ovvc/crates/ovvc-client/Cargo.toml`
- Modify: `ovvc/crates/ovvc-daemon/Cargo.toml`
- Modify: `ovvc/crates/ovvc-frontend/Cargo.toml`
- Modify: `ovvc/crates/ovvc-gui/Cargo.toml`
- Modify: `ovvc/crates/ovvc-irc/Cargo.toml`
- Modify: `ovvc/crates/ovvc-rtc/Cargo.toml`
- Modify: `ovvc/crates/ovvc-tui/Cargo.toml`
- Modify: `ovvc/crates/ovvc-theme/Cargo.toml`
- Delete: the twelve moved crate directories, `crates/ovvc-server`, `crates/ovvc-sdk`

**Interfaces:**
- Consumes: the `ovvc-utils` workspace from Task 2.
- Produces: the same `ovvc` crate graph, minus the moved crates, with every consumer resolving the sibling copies.

- [ ] **Step 1: Add the moved crates to `[workspace.dependencies]`**

In `ovvc/Cargo.toml`:

```toml
ovvc-core = { path = "../ovvc-utils/crates/ovvc-core" }
ovvc-crypto = { path = "../ovvc-utils/crates/ovvc-crypto" }
ovvc-config = { path = "../ovvc-utils/crates/ovvc-config" }
ovvc-erasure = { path = "../ovvc-utils/crates/ovvc-erasure" }
ovvc-store = { path = "../ovvc-utils/crates/ovvc-store" }
ovvc-nat = { path = "../ovvc-utils/crates/ovvc-nat" }
ovvc-media = { path = "../ovvc-utils/crates/ovvc-media" }
ovvc-control = { path = "../ovvc-utils/crates/ovvc-control" }
ovvc-ipc = { path = "../ovvc-utils/crates/ovvc-ipc" }
ovvc-client-api = { path = "../ovvc-utils/crates/ovvc-client-api" }
ovvc-remote = { path = "../ovvc-utils/crates/ovvc-remote" }
ovvc-net = { path = "../ovvc-utils/crates/ovvc-net" }
```

- [ ] **Step 2: Rewrite the consumer manifests**

For each row, replace `ovvc-X = { path = "../ovvc-X" }` with `ovvc-X.workspace = true`:

| Manifest | Crates |
| --- | --- |
| `crates/ovvc-audio` | core, media |
| `crates/ovvc-cli` | config, control, core, ipc, net, remote |
| `crates/ovvc-client` | client-api, control, core, ipc, media, net, store |
| `crates/ovvc-daemon` | config, control, core, crypto, ipc, media, nat, net, remote |
| `crates/ovvc-frontend` | config, control, core, ipc, media |
| `crates/ovvc-gui` | control, config, core, ipc, media |
| `crates/ovvc-irc` | core, remote |
| `crates/ovvc-rtc` | core, crypto, media, nat |
| `crates/ovvc-tui` | config, control, core, ipc, remote, media |
| `crates/ovvc-theme` | config |

Leave retained intra-repo deps (for example `ovvc-client`, `ovvc-gui`) as path deps.

- [ ] **Step 3: Repoint the vendored patches**

```toml
[patch.crates-io]
libp2p-noise = { path = "../ovvc-utils/vendor/libp2p-noise" }
str0m-rust-crypto = { path = "../ovvc-utils/vendor/str0m-rust-crypto" }
```

- [ ] **Step 4: Shrink the members list and delete the moved trees**

Remove the twelve moved crates plus `crates/ovvc-server` and `crates/ovvc-sdk` from `members`. Then:

```sh
rm -rf crates/ovvc-core crates/ovvc-erasure crates/ovvc-crypto \
  crates/ovvc-config crates/ovvc-store crates/ovvc-nat crates/ovvc-media \
  crates/ovvc-control crates/ovvc-ipc crates/ovvc-client-api \
  crates/ovvc-remote crates/ovvc-net crates/ovvc-server crates/ovvc-sdk
```

- [ ] **Step 5: Regenerate the lock and check**

```sh
cargo check --workspace --all-targets
```
Expected: success. Then run `cargo check --workspace --all-targets --locked` to confirm the lock is current.

- [ ] **Step 6: Run the test suite the way CI does**

```sh
cargo test --workspace --locked --exclude ovvc-daemon
cargo test -p ovvc-daemon --bins --locked
for test in crates/ovvc-daemon/tests/*.rs; do
  name=$(basename "$test" .rs)
  cargo test -p ovvc-daemon --test "$name" --locked -- --test-threads=1
done
```
Expected: all pass.

- [ ] **Step 7: Windows check**

Run the MSVC check on the win10-dev guest. Expected: success.

- [ ] **Step 8: Commit**

```sh
git add -A
git commit -m "workspace: consume the ovvc-utils foundation crates"
```

### Task 6: Repoint fuzz, scripts and packaging

**Files:**
- Modify: `ovvc/fuzz/Cargo.toml`
- Modify: `ovvc/scripts/build-musl.sh`
- Modify: `ovvc/scripts/test-all-infra.sh`
- Modify: `ovvc/docs/PACKAGING.md`
- Modify: `ovvc/README.md`

**Interfaces:**
- Consumes: Task 5's sibling paths.
- Produces: no stale path or `-p ovvc-server` left in `ovvc`.

- [ ] **Step 1: Repoint the fuzz workspace**

In `fuzz/Cargo.toml`, change the five moved path deps to `../../ovvc-utils/crates/...` and add:

```toml
[patch.crates-io]
libp2p-noise = { path = "../../ovvc-utils/vendor/libp2p-noise" }
str0m-rust-crypto = { path = "../../ovvc-utils/vendor/str0m-rust-crypto" }
```

- [ ] **Step 2: Verify the fuzz manifest resolves**

Run: `cargo metadata --manifest-path fuzz/Cargo.toml --no-deps --format-version 1 >/dev/null`
Expected: success, with no path error.

- [ ] **Step 3: Remove the server steps from the scripts**

In `scripts/build-musl.sh`, delete the `-p ovvc-server` build. In `scripts/test-all-infra.sh`, delete the `cargo test -p ovvc-server --test run` line. In both, point the SDK step at `../ovvc-sdk` with `OVVC_DAEMON_BIN` or `OVVC_DAEMON_SRC`. Create `ovvc-server/scripts/build-musl.sh` carrying the server-only musl build that was removed, with the same target and flags.

- [ ] **Step 4: Syntax-check the scripts**

Run: `bash -n scripts/build-musl.sh scripts/test-all-infra.sh`
Expected: no output.

- [ ] **Step 5: Update packaging and README text**

`docs/PACKAGING.md` and `README.md` no longer claim the server binary ships from this repo. Link to the `ovvc-server` and `ovvc-sdk` repos and state the sibling layout.

- [ ] **Step 6: Confirm no stale references**

Run:
```sh
grep -rn "ovvc-server\|ovvc-sdk" scripts README.md docs/PACKAGING.md || true
```
Expected: only links or sibling-checkout instructions, no build commands in this repo.

- [ ] **Step 7: Commit**

```sh
git add -A
git commit -m "build: repoint fuzz and packaging at the split repositories"
```

### Task 7: Extend the version-pin check across repositories

**Files:**
- Modify: `ovvc/scripts/check-version-pins.sh`
- Modify: `ovvc/docs/VERSIONS.md`
- Create: `ovvc/scripts/tests/check-version-pins.sh`

**Interfaces:**
- Consumes: `docs/VERSIONS.md`'s `pins` block and each repo root.
- Produces:
  ```sh
  scripts/check-version-pins.sh \
    [--doc <path>] \
    [--root <repo>=<dir>]... \
    [--only <repo>]
  ```
  Exit 0 only when every selected pin matches. A missing root for a selected repo is an error.

- [ ] **Step 1: Write the failing fixture test**

`scripts/tests/check-version-pins.sh`:

```sh
#!/usr/bin/env bash
set -euo pipefail
root=$(mktemp -d)
mkdir -p "$root/docs" "$root/one/src" "$root/two/src"
{
  printf '```pins\n'
  printf 'A=1 one\n'
  printf 'B=2 two\n'
  printf '```\n'
} >"$root/docs/VERSIONS.md"
printf 'const A: &str = "1";\n' >"$root/one/src/lib.rs"
printf 'const B: &str = "2";\n' >"$root/two/src/lib.rs"
"$(dirname "$0")/../check-version-pins.sh" --doc "$root/docs/VERSIONS.md" \
  --root "one=$root/one" --root "two=$root/two"
sed -i 's/A=1/A=3/' "$root/docs/VERSIONS.md"
if "$(dirname "$0")/../check-version-pins.sh" --doc "$root/docs/VERSIONS.md" \
  --root "one=$root/one" --root "two=$root/two"; then
  echo "mismatch was not caught" >&2; exit 1
fi
"$(dirname "$0")/../check-version-pins.sh" --doc "$root/docs/VERSIONS.md" \
  --root "one=$root/one" --only one
rm -rf "$root"
```

- [ ] **Step 2: Run it to see it fail**

Run: `bash scripts/tests/check-version-pins.sh`
Expected: FAIL, because the script does not accept `--doc`, `--root` or `--only`.

- [ ] **Step 3: Implement the arguments**

Parse the three options with `while` and `case`. Store roots in an associative array. For each pin line:

```sh
name="${pin%%=*}"
rest="${pin#*=}"
want="${rest%% *}"
repo="${rest#* }"
```

Skip a pin when `--only` is set and `repo != only`. Fail when a selected pin's repo has no root. Grep only that root.

- [ ] **Step 4: Add the repo column to every pin and to the table**

In the `pins` block in `docs/VERSIONS.md`, append the owner to every line: `ovvc` for `ABI_VERSION`, `ovvc-sdk` for `SDK_VERSION`, `ovvc-utils` for everything else, `ovvc-server` for any future server pin.

In the "pinned set" table, add a `Repo` column with the same values, and change the `Consumer` column to name the crate and repo where they differ.

- [ ] **Step 5: Run the fixture and the real gate**

```sh
bash scripts/tests/check-version-pins.sh
scripts/check-version-pins.sh \
  --doc docs/VERSIONS.md \
  --root ovvc=. \
  --root ovvc-utils=../ovvc-utils \
  --root ovvc-sdk=../ovvc-sdk \
  --root ovvc-server=../ovvc-server
```
Expected: both pass. Then temporarily change one constant and confirm the script fails.

- [ ] **Step 6: Commit**

```sh
git add scripts/check-version-pins.sh scripts/tests/check-version-pins.sh docs/VERSIONS.md
git commit -m "release: check version pins across the split repositories"
```

---

## Phase 4: Server features

### Task 8: Server configuration and CLI subcommands

**Files:**
- Create: `ovvc-server/crates/ovvc-server-core/src/config.rs`
- Create: `ovvc-server/crates/ovvc-server-core/src/error.rs`
- Modify: `ovvc-server/crates/ovvc-server-core/src/lib.rs`
- Modify: `ovvc-server/crates/ovvc-server/src/main.rs`
- Modify: `ovvc-server/crates/ovvc-server/tests/cli.rs`

**Interfaces:**
- Consumes: `ovvc_core::Identity`, `ovvc_net::transport_identity`.
- Produces:
  ```rust
  pub struct ServerConfig {
      pub data_dir: PathBuf,
      pub relay: bool,
      pub relay_listen: Vec<String>,
      pub guilds: Vec<GuildConfig>,
  }
  pub struct GuildConfig {
      pub id: String,
      pub name: Option<String>,
      pub mode: GuildMode,
      pub listen: Vec<String>,
  }
  pub enum GuildMode { Hosted, RelayOnly }
  impl ServerConfig {
      pub fn load(path: &Path) -> Result<Self, ConfigError>;
      pub fn default_for(data_dir: PathBuf) -> Self;
  }
  ```
  CLI: `serve`, `guild create --bundle`, `guild import --guild --bundle [--from]`, `guild list`, `identity show`.

- [ ] **Step 1: Write the failing config tests**

In `config.rs`:

```rust
#[test]
fn defaults_apply_when_optional_keys_are_absent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.toml");
    std::fs::write(&path, "data_dir = \"/tmp/ovvc\"\n").unwrap();
    let config = ServerConfig::load(&path).unwrap();
    assert!(config.relay);
    assert_eq!(config.relay_listen, vec!["/ip4/0.0.0.0/tcp/7000"]);
    assert!(config.guilds.is_empty());
}

#[test]
fn an_invalid_guild_mode_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.toml");
    let body = r#"
data_dir = "/tmp/ovvc"
[[guilds]]
id = "00"
mode = "bogus"
"#;
    std::fs::write(&path, body).unwrap();
    assert!(ServerConfig::load(&path).is_err());
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cd ovvc-server && cargo test -p ovvc-server-core config`
Expected: FAIL, because the module does not exist.

- [ ] **Step 3: Implement `config.rs` and `error.rs`**

`data_dir` is required. `relay` defaults true, `relay_listen` defaults to `/ip4/0.0.0.0/tcp/7000`, `guilds` defaults empty, `GuildConfig.listen` defaults to `/ip4/0.0.0.0/tcp/0`, `GuildMode` defaults to `Hosted`. Deserialize with serde, and map `toml::de::Error` into `ConfigError`.

- [ ] **Step 4: Restructure the CLI**

Use a `#[derive(Parser)]` root with global `--config`, `--identity`, `--data-dir` and a required subcommand. A global `--data-dir` overrides the config's `data_dir`. `serve` loads the config, uses `--listen` as an override for `relay_listen`, loads or creates the identity at `<data_dir>/server-identity.key`, starts the relay when `relay` is true, and waits for ctrl_c or SIGTERM. `identity show` prints:

```
author: <hex>
peer: <peer-id>
```

- [ ] **Step 5: Update the CLI tests**

Replace the old `--help` assertions with:

```rust
#[test]
fn help_lists_the_subcommands() {
    let out = Command::new(BIN).arg("--help").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    for word in ["serve", "guild", "identity"] {
        assert!(text.contains(word), "missing {word} in {text}");
    }
}

#[test]
fn identity_show_prints_author_and_peer() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .args(["identity", "show", "--identity"])
        .arg(dir.path().join("server.key"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("author:"));
    assert!(text.contains("peer:"));
}
```

- [ ] **Step 6: Run the tests**

```sh
cd ovvc-server
cargo test -p ovvc-server-core config
cargo test -p ovvc-server --test cli
```
Expected: PASS.

- [ ] **Step 7: Commit**

```sh
cd ovvc-server
git add -A
git commit -m "server: add typed configuration and the serve/guild/identity CLI"
```

### Task 9: Guild host over ovvc-net and ovvc-store

**Files:**
- Create: `ovvc-server/crates/ovvc-server-core/src/host.rs`
- Modify: `ovvc-server/crates/ovvc-server-core/src/lib.rs`
- Modify: `ovvc-server/crates/ovvc-server/src/main.rs`
- Create: `ovvc-server/crates/ovvc-server/tests/host.rs`
- Create: `ovvc-server/crates/ovvc-server/tests/support/mod.rs`

**Interfaces:**
- Consumes:
  - `ovvc_store::Store::open(&Path) -> ovvc_core::Result<Store>`
  - `ovvc_core::shared_storage(Store) -> SharedStorage`
  - `ovvc_net::node::{NodeConfig, NodeHandle, start}`
  - `ovvc_core::Storage::{get_guild, roster_established, create_guild_with_id, append_member_joined, adopt_roster, list_members}`
- Produces:
  ```rust
  pub struct GuildStatus {
      pub id: GuildId,
      pub name: String,
      pub listening: Vec<Multiaddr>,
      pub connected: usize,
  }
  pub struct Host { /* private */ }
  impl Host {
      pub fn open(data_dir: PathBuf, identity: Identity) -> Result<Self, HostError>;
      pub fn guilds(&self) -> Vec<GuildStatus>;
      pub async fn start_all(&mut self, modes: &[GuildConfig]) -> Result<(), HostError>;
      pub async fn start_guild(&mut self, id: GuildId, listen: Vec<Multiaddr>) -> Result<(), HostError>;
      pub async fn shutdown(mut self);
  }
  ```

- [ ] **Step 1: Write the test support fixture**

`tests/support/mod.rs` exposes (with `use ovvc_core::Storage;` at the top):

```rust
pub fn identity(seed: u8) -> ovvc_core::Identity {
    ovvc_core::Identity::from_seed([seed; 32])
}

pub fn guild_root(data_dir: &Path, id: GuildId) -> PathBuf {
    data_dir.join("guilds").join(id.to_hex())
}

pub fn create_guild(data_dir: &Path, id: GuildId, owner: &Identity, server: Option<&Identity>) -> PathBuf {
    let root = guild_root(data_dir, id);
    std::fs::create_dir_all(&root).unwrap();
    let mut store = ovvc_store::Store::open(&root).unwrap();
    store.create_guild_with_id(id, "test", "owner", owner).unwrap();
    if let Some(server) = server {
        store.append_member_joined(id, "server", server).unwrap();
    }
    store.adopt_roster(id, owner).unwrap();
    root
}
```

- [ ] **Step 2: Write the failing host tests**

In `tests/host.rs`:

```rust
#[tokio::test]
async fn open_refuses_a_guild_directory_without_a_roster() {
    let dir = tempfile::tempdir().unwrap();
    let id = GuildId([7; 32]);
    let root = guild_root(dir.path(), id);
    std::fs::create_dir_all(&root).unwrap();
    let mut store = ovvc_store::Store::open(&root).unwrap();
    store.create_guild_with_id(id, "test", "owner", &identity(1)).unwrap();
    drop(store);
    let error = Host::open(dir.path().to_path_buf(), identity(2)).unwrap_err();
    assert!(matches!(error, HostError::RosterMissing { .. }));
}

#[tokio::test]
async fn two_guilds_bind_different_ports() {
    let dir = tempfile::tempdir().unwrap();
    let owner = identity(1);
    let server = identity(2);
    for seed in [7u8, 8u8] {
        create_guild(dir.path(), GuildId([seed; 32]), &owner, Some(&server));
    }
    let mut host = Host::open(dir.path().to_path_buf(), server).unwrap();
    host.start_all(&[]).await.unwrap();
    let ports: Vec<u16> = host.guilds().iter()
        .flat_map(|g| g.listening.iter().filter_map(|a| a.iter().find_map(|p| match p {
            libp2p::multiaddr::Protocol::Tcp(port) => Some(*port),
            _ => None,
        })))
        .collect();
    assert_eq!(ports.len(), 2);
    assert_ne!(ports[0], ports[1]);
    host.shutdown().await;
}
```

- [ ] **Step 3: Run them to see them fail**

Run: `cd ovvc-server && cargo test -p ovvc-server --test host`
Expected: FAIL, because `Host` does not exist.

- [ ] **Step 4: Implement `Host::open`**

Create `<data_dir>/guilds`. For each entry that is a directory whose name decodes to a 32-byte hex `GuildId`: open the store, require `get_guild(id)` to be `Some`, require `roster_established(id) == true`, otherwise return `HostError::RosterMissing { dir, guild: id }`. Ignore non-hex directory names.

- [ ] **Step 5: Implement `start_guild` and `start_all`**

For each guild, build:

```rust
let store = ovvc_store::Store::open(&root)?;
let shared = ovvc_core::shared_storage(store);
let mut config = NodeConfig::new(&self.identity, id, shared);
config.listen = if listen.is_empty() {
    vec!["/ip4/0.0.0.0/tcp/0".parse()?]
} else {
    listen
};
let handle = ovvc_net::node::start(config, self.event_tx.clone()).await?;
```

Store the handle. A single `mpsc::UnboundedReceiver<NodeEvent>` drains and logs in a spawned task. `start_all` matches each discovered guild id against `modes`. A guild whose mode is `GuildMode::RelayOnly` is skipped, so the relay carries its traffic but no node is started. A guild with no config entry starts with an ephemeral listen address. Expose `NodeHandle::status().listening` and `connected.len()` through `GuildStatus`.

- [ ] **Step 6: Wire `serve` and `guild list`**

`serve` opens the host, starts the relay when `config.relay` is true, calls `start_all(&config.guilds)`, prints one `listening:` line per guild address, waits for ctrl_c or SIGTERM, calls `shutdown`, prints `shutting down`. A top-level `--relay-only` flag starts the relay and no guild nodes.

`guild list` opens the host without starting nodes and prints one line per guild:

```
<id>  <name>  listening=<n>  connected=<n>
```

- [ ] **Step 7: Run the tests**

```sh
cd ovvc-server
cargo test -p ovvc-server --test host
cargo test -p ovvc-server --test run
```
Expected: PASS, and the relay lifecycle test still passes.

- [ ] **Step 8: Commit**

```sh
cd ovvc-server
git add -A
git commit -m "server: host multiple guilds from per-guild stores"
```

### Task 10: Owner-founded bundle import with parity verification

**Files:**
- Create: `ovvc-server/crates/ovvc-server-core/src/bundle.rs`
- Create: `ovvc-server/crates/ovvc-server-core/src/import.rs`
- Modify: `ovvc-server/crates/ovvc-server-core/src/lib.rs`
- Modify: `ovvc-server/crates/ovvc-server-core/src/error.rs`
- Modify: `ovvc-server/crates/ovvc-server/src/main.rs`
- Create: `ovvc-server/crates/ovvc-server/tests/bundle.rs`

**Interfaces:**
- Consumes:
  - `ovvc_core::Storage::{get_guild, events_after, import_event, roster_established, list_members}`
  - `ovvc_core::SyncCursor::start()` and `SyncCursor::after(&SignedEvent)`
  - `ovvc_erasure::{encode, reconstruct, ShardManifest, Shard}`
- Produces:
  ```rust
  #[derive(Debug, Deserialize)]
  pub struct BundleManifest { pub format: u32, pub guild: String, pub founder: String }

  pub struct ImportReport { pub guild: GuildId, pub events: usize, pub parity_checked: bool }

  pub fn import_bundle(
      bundle: &Path,
      data_dir: &Path,
      server_author: AuthorId,
  ) -> Result<ImportReport, ImportError>;
  ```

- [ ] **Step 1: Define the bundle layout**

```
<bundle>/
  manifest.toml       format = 1, guild = "<hex>", founder = "<hex>"
  store/              a copy of a peer's ovvc store root
  parity/             optional
    <batch>/manifest.toml
    <batch>/shard-<n>.bin
```

`parity/<batch>/manifest.toml`:

```toml
guild = "<hex>"
batch = 0
k = 2
n = 3
total_bytes = 4096
content_blake3 = "<hex>"
shard_blake3 = ["<hex>", "<hex>", "<hex>"]
merkle_root = "<hex>"
```

- [ ] **Step 2: Write the failing import tests**

In `tests/bundle.rs`:

```rust
#[test]
fn a_valid_bundle_imports() {
    let dir = tempfile::tempdir().unwrap();
    let owner = support::identity(1);
    let server = support::identity(2);
    let id = GuildId([7; 32]);
    let source = support::create_guild(dir.path().join("peer").as_path(), id, &owner, Some(&server));
    let bundle = make_bundle(dir.path(), &source, id, &owner, None);
    let report = import_bundle(&bundle, &dir.path().join("server"), server.author_id()).unwrap();
    assert_eq!(report.guild, id);
    assert!(report.events > 0);
    assert!(!report.parity_checked);
}

#[test]
fn a_bundle_without_the_server_is_refused() {
    // owner creates and adopts without adding the server
    let error = import_bundle(&bundle, &dest, server.author_id()).unwrap_err();
    assert!(matches!(error, ImportError::ServerNotMember { .. }));
    assert!(!guild_root(&dest, id).exists(), "partial guild left behind");
}

#[test]
fn bad_parity_is_refused_and_leaves_no_directory() {
    // valid bundle, then flip one parity shard byte
    assert!(matches!(error, ImportError::Parity { .. }));
    assert!(!guild_root(&dest, id).exists());
}

#[test]
fn a_bundle_without_a_roster_is_refused() {
    assert!(matches!(error, ImportError::RosterMissing));
    assert!(!guild_root(&dest, id).exists());
}

#[test]
fn founder_mismatch_is_refused() {
    assert!(matches!(error, ImportError::FounderMismatch { .. }));
}

#[test]
fn an_existing_destination_is_refused() {
    assert!(matches!(error, ImportError::DestinationExists { .. }));
}
```

`make_bundle` has this signature and copies the peer store root to `<bundle>/store`, writes `manifest.toml`, and optionally writes one parity batch built with `ovvc_erasure::encode`:

```rust
fn make_bundle(
    root: &Path,
    source: &Path,
    id: GuildId,
    founder: &Identity,
    parity: Option<&[u8]>,
) -> PathBuf;
```

Each negative test builds its own fixture with the support helper, for example:

```rust
let dest = dir.path().join("server");
let source = support::create_guild(dir.path().join("peer").as_path(), id, &owner, None);
let bundle = make_bundle(dir.path(), &source, id, &owner, None);
let error = import_bundle(&bundle, &dest, server.author_id()).unwrap_err();
assert!(matches!(error, ImportError::ServerNotMember { .. }));
assert!(!dest.join("guilds").join(id.to_hex()).exists());
```

- [ ] **Step 3: Run them to see them fail**

Run: `cd ovvc-server && cargo test -p ovvc-server --test bundle`
Expected: FAIL, because `import_bundle` does not exist.

- [ ] **Step 4: Implement the temp-directory import**

```rust
let temp = data_dir.join("guilds").join(format!(".tmp-{}-{}", id.to_hex(), std::process::id()));
let _guard = TempDirGuard::new(&temp);   // removes on drop unless disarmed
let mut dest = Store::open(&temp)?;
// page the source with SyncCursor::start(), import_event each event
// require roster_established, then list_members contains server_author
// verify parity if present
std::fs::rename(&temp, final_dir)?;
```

Refuse a non-empty `final_dir` before starting. On any error the guard removes `temp`, so no partial guild survives.

- [ ] **Step 5: Verify parity**

For each `parity/<batch>`: read the manifest, build `ShardManifest` and `Vec<Option<Shard>>`, call `ovvc_erasure::reconstruct`, and compare `blake3::hash(&bytes).to_hex()` with `content_blake3`. Return `ImportError::Parity` on a missing manifest, a short shard set, a corrupt shard, or a hash mismatch.

- [ ] **Step 6: Wire the CLI**

`guild create --bundle <dir>` and `guild import --guild <hex> --bundle <dir>` both call `import_bundle` with the server author id and print:

```
hosted <guild> (<events> events, parity checked|not present)
```

`guild import --from <multiaddr>` returns a non-zero exit with:

```
live fetch from <peer> for guild <guild> is not implemented yet; use --bundle
```

Add an integration test asserting that message and exit code.

- [ ] **Step 7: Run the tests**

```sh
cd ovvc-server
cargo test -p ovvc-server-core
cargo test -p ovvc-server --test bundle --test host --test cli
```
Expected: PASS.

- [ ] **Step 8: Commit**

```sh
cd ovvc-server
git add -A
git commit -m "server: import owner-founded guild bundles with roster and parity checks"
```

### Task 11: Server and SDK CI, documentation and final verification

**Files:**
- Create: `ovvc-server/.github/workflows/ci.yml`
- Create: `ovvc-sdk/.github/workflows/ci.yml`
- Create: `ovvc-utils/.github/workflows/ci.yml`
- Modify: `ovvc/.github/workflows/ci.yml`
- Modify: `ovvc/docs/ARCHITECTURE.md`
- Modify: `ovvc/README.md`
- Modify: `ovvc-design/wiki/Architecture.md`

**Interfaces:**
- Consumes: all previous tasks.
- Produces: CI workflows that reproduce the sibling layout, and documentation that matches the four repos.

- [ ] **Step 1: Add the sibling checkout to every ovvc CI job**

The `ovvc` checkout must live in a directory named `ovvc`, beside `ovvc-utils`, so `../ovvc-utils` resolves exactly as it does locally. Add to every job:

```yaml
    defaults:
      run:
        working-directory: ovvc
    steps:
      - name: Check out ovvc
        uses: actions/checkout@v4
        with:
          path: ovvc
          persist-credentials: false

      - name: Check out ovvc-utils
        uses: actions/checkout@v4
        with:
          repository: connythecreator/ovvc-utils
          path: ovvc-utils
          persist-credentials: false
```

Keep each job's existing steps and path filters. The working directory change applies to every `run` step in the job.

- [ ] **Step 2: Write the ovvc-utils workflow**

Linux job: fmt on changed files, `cargo check --workspace --all-targets --locked`, clippy `-D warnings`, `cargo test --workspace --locked`, MSRV 1.95 job, Windows MSVC job. No sibling checkout is needed.

- [ ] **Step 3: Write the ovvc-server workflow**

Check out `ovvc-server` at `ovvc-server` and `ovvc-utils` at `ovvc-utils`, set `defaults.run.working-directory: ovvc-server`, then run the same Linux job and the Windows check.

- [ ] **Step 4: Write the ovvc-sdk workflow**

Check out `ovvc-sdk`, `ovvc-utils` and `ovvc` as siblings, set `defaults.run.working-directory: ovvc-sdk`, and set `OVVC_DAEMON_SRC: ${{ github.workspace }}/ovvc`. Install the same X11 and Wayland packages the main CI uses. Run `cargo test --workspace --locked`, then `cargo test --test daemon_e2e -- --test-threads=1`.

- [ ] **Step 5: Add the version-pin job to utils and SDK CI**

Each workflow checks out `ovvc` at `ovvc` and runs its own slice:

```yaml
      - name: Version pins
        run: |
          cd ovvc-utils
          ../ovvc/scripts/check-version-pins.sh \
            --doc ../ovvc/docs/VERSIONS.md \
            --root ovvc-utils=. \
            --only ovvc-utils
```

The SDK job uses `--root ovvc-sdk=. --only ovvc-sdk`. The server has no pin in this slice and runs no pins job.

- [ ] **Step 6: Update the documentation**

`docs/ARCHITECTURE.md` and `ovvc-design/wiki/Architecture.md` get the four-repo graph and the foundation boundary. `README.md` gets the sibling clone layout. `docs/VERSIONS.md` already has the repo column from Task 7.

- [ ] **Step 7: Run the whole gate from a clean tree**

```sh
cd ovvc-utils && cargo test --workspace --locked
cd ../ovvc-server && cargo test --workspace --locked
cd ../ovvc-sdk && OVVC_DAEMON_SRC=../ovvc cargo test --workspace --locked
cd ../ovvc && cargo test --workspace --locked --exclude ovvc-daemon
cd ../ovvc && cargo test -p ovvc-daemon --bins --locked
cd ../ovvc && scripts/check-version-pins.sh \
  --doc docs/VERSIONS.md \
  --root ovvc=. --root ovvc-utils=../ovvc-utils \
  --root ovvc-sdk=../ovvc-sdk --root ovvc-server=../ovvc-server
```
Expected: every command passes.

- [ ] **Step 8: Commit each repository**

```sh
cd ovvc-utils && git add -A && git commit -m "ci: add the foundation workspace pipeline"
cd ../ovvc-server && git add -A && git commit -m "ci: add the server pipeline and docs"
cd ../ovvc-sdk && git add -A && git commit -m "ci: add the SDK pipeline"
cd ../ovvc && git add -A && git commit -m "docs: describe the four-repository layout"
```

---

## Self-Review Notes

- Spec coverage: utils contents (Task 2), server relay (Task 3), SDK (Task 4), ovvc switch (Task 5), fuzz and scripts (Task 6), pins (Task 7), config and CLI (Task 8), host (Task 9), bundle import and migration stub (Task 10), CI and docs (Task 11).
- The server is a headless `NodeHandle` per guild, so no new protocol is introduced.
- The human-owner rule is enforced by verification, never by the server signing founder events.
- Paths are consistent: workspace roots use `../ovvc-utils`, crate manifests use `.workspace = true`.
