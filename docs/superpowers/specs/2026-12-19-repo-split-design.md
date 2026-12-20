# Repository split: ovvc-utils, ovvc-server, ovvc-sdk

Date: 2026-12-19
Status: draft, awaiting approval

## Intent

`ovvc` is one Cargo workspace of 26 crates. The server is a 148-line relay
binary and the SDK is a 694-line daemon client sitting beside the daemon, the
client facade and the GUI. The server is growing from a relay into an
authoritative guild host, and the SDK is meant to ship on its own release
cadence to external tools. Both need the same foundation the daemon already
uses: identities, signed events, the shard store, the libp2p transport and the
wire types.

This split gives each deliverable its own repository and one shared foundation
workspace:

- `ovvc` (existing) keeps the daemon, client facade, CLI, TUI, GUI, media
  devices, plugin host and IRC gateway.
- `ovvc-utils` (new) becomes the foundation workspace, holding every crate that
  touches neither UI nor devices, and is consumed by the other three repos.
- `ovvc-server` (new) becomes the authoritative guild host and relay.
- `ovvc-sdk` (new) becomes the standalone client SDK over the daemon IPC.

The intent is not to publish to crates.io. `publish = false` stays on every
crate. The intent is independent history, CI and releases for the server and
the SDK, with a single source of truth for the parts they share with the
daemon.

## Goals

- Move the foundation crates into `ovvc-utils` with their history.
- Leave the `ovvc` workspace building and its test suite green after the move.
- Create a runnable `ovvc-server` repo whose first slice is today's relay plus a
  guild-host skeleton over `ovvc-net::node` and `ovvc-store`.
- Create an `ovvc-sdk` repo containing the current SDK crate, tested against a
  real `ovvc-daemon` built from the `ovvc` repo.
- Keep the Windows MSVC cross-check and the no-CMake rule green in every repo.
- Keep `docs/VERSIONS.md` the single pinned-contract document.

## Non-goals

- No new server protocol. The server speaks the existing guild protocol through
  `ovvc-net`.
- No live P2P-to-server guild migration in this slice. The interface and the
  local bundle import land, the peer fetch is a stub.
- No publishing to crates.io and no semver support policy yet.
- No GUI, TUI, audio, video or RTC code moves into `ovvc-utils`.
- No rewriting of the store format, IPC wire or guild protocol.

## Anti-goals

- A second copy of `ovvc-core`, `ovvc-store` or `ovvc-net` living in two repos.
- The server reimplementing the guild protocol beside `ovvc-net`.
- `ovvc-utils` depending on any crate that stays in `ovvc`, which would make
  the split circular.
- A fresh-clone build that silently uses a stale local checkout.

## Constraints

- **No CMake, pkg-config or host probing.** The workspace already patches
  `libp2p-noise` (to keep `ring` out) and `str0m-rust-crypto` (to avoid
  `aws-lc-sys`). Those vendored copies and the `[patch.crates-io]` table must
  travel with the crates that need them.
- **Windows.** `ovvc-ipc` carries `windows-sys`, `ovvc-store` uses platform file
  modes and `ovvc-net` uses sockets. Every repo gets a Windows MSVC job.
- **Rust 1.95** is the workspace floor because of the egui stack. Crates that
  move to `ovvc-utils` do not inherit that floor, but keeping one floor across
  repos avoids surprises, so `ovvc-utils` also declares 1.95.
- **Edition 2024, resolver 3** everywhere.
- **Version pins are a release gate.** `scripts/check-version-pins.sh` greps
  the crate tree, so it must learn where the moved constants live.
- **Existing verification expectations.** Real multi-process runs, not only
  unit tests. The daemon E2E suites stay in `ovvc`, the SDK E2E stays real.
- **Licence: GPLv3 on all code.** Every repo carries the GPLv3 `LICENSE`, and
  every manifest declares `license = "GPL-3.0-or-later"`. `ovvc`'s root
  `LICENSE` is already GPLv3, but its manifests still say
  `MIT OR Apache-2.0`. That mismatch is fixed as part of this split, before
  any crate moves, so all four repos start consistent. The third-party notices
  under `LICENSES/` stay as they are.

## Approach

Three shapes were considered.

1. **Foundation workspace.** Move every lower layer that touches neither UI nor
   devices into `ovvc-utils` and let all three other repos depend on it. One
   source of truth, and the store, transport and wire types that the server and
   SDK need are all there. Cost: real surgery on the monorepo.
2. **Narrow shared set.** Move only the crates the daemon and server both use
   today. The SDK then depends on the monorepo or vendors the IPC and remote
   crates. Cheaper now, but it either recreates a cross-repo cycle or creates a
   second copy of the wire types.
3. **Thin utilities.** `ovvc-utils` holds only newly factored helpers and each
   repo keeps its own copy of the foundation. This guarantees drift in the
   signed-event format and the store layout, which are exactly the things that
   must not drift.

**Chosen: 1.** The user picked it on 2026-12-19. Options 2 and 3 both fail the
anti-goals above.

## Repository map

### `ovvc-utils` (new, foundation workspace)

Members, in dependency order:

| Crate | Depends on (in-repo) | Notes |
| --- | --- | --- |
| `ovvc-core` | none | identities, signed events, ids, permissions, policy, markdown |
| `ovvc-erasure` | none | Reed-Solomon parity |
| `ovvc-crypto` | core | media key schedule, hybrid signatures |
| `ovvc-config` | core | layered config schema |
| `ovvc-store` | core | redb shards, event segment logs, blobs |
| `ovvc-nat` | none | STUN, mapping, punch planning |
| `ovvc-media` | core | media packet, jitter, codec, courier types and the emulator |
| `ovvc-control` | core, media | presence, voice, control frames |
| `ovvc-ipc` | core, control | daemon wire, `windows-sys` for named pipes |
| `ovvc-client-api` | core, control, ipc, media | request/reply types |
| `ovvc-remote` | core, control, ipc, client-api, media | attach facade |
| `ovvc-net` | core, control, media, nat, store | libp2p node, courier, announce |

Also moved:

- `vendor/libp2p-noise` and `vendor/str0m-rust-crypto`, with the same
  `[patch.crates-io]` table.
- A `[workspace.dependencies]` table carrying every key the moved crates use,
  copied from the `ovvc` root manifest and trimmed to what they need.
- `rust-toolchain`-equivalent metadata, edition 2024, resolver 3, MSRV 1.95.
- The canonical `scripts/check-version-pins.sh` stays in `ovvc` and gains the
  `--doc`, `--root` and `--only` arguments described below. No copy of it
  lives in this repo.
- CI: fmt on changed files, `cargo check`, clippy `-D warnings`, tests, MSRV
  check, Windows MSVC check.

`ovvc-media` moves whole. Its device-free boundary is already true (`serde`,
`thiserror`, `time`, `ovvc-core` only). Audio, video and RTC stay in `ovvc`.

### `ovvc` (existing repo, after the move)

Keeps `ovvc-client`, `ovvc-daemon`, `ovvc-cli`, `ovvc-tui`, `ovvc-gui`,
`ovvc-frontend`, `ovvc-theme`, `ovvc-plugin`, `ovvc-audio`, `ovvc-rtc`,
`ovvc-video` and `ovvc-irc`.

Removes `crates/ovvc-server` and `crates/ovvc-sdk`, which become their own
repos. Every retained crate that used a moved crate switches to the sibling
path dependency. No retained crate is depended on by a moved crate, so the
split is a clean lower layer.

The `[patch.crates-io]` table points at the vendored copies in `ovvc-utils`
while `ovvc-rtc` still needs `str0m-rust-crypto`, so a single copy is
maintained.

### `ovvc-server` (new)

Workspace with two crates:

- `crates/ovvc-server`: the binary. CLI, logging, signals, wiring.
- `crates/ovvc-server-core`: the library. Relay behaviour, guild host,
  migration interface, admin surface. Tests live against this crate.

Depends on `ovvc-utils`: `ovvc-core`, `ovvc-crypto`, `ovvc-erasure`,
`ovvc-store`, `ovvc-net`, `ovvc-control`, plus `clap`, `tokio`, `anyhow`,
`libp2p`, `serde`, `toml`, `directories`.

The server owns its own config schema and loader in `ovvc-server-core`.
`ovvc-config` returns the fixed daemon/client `Config` and its public API is
not generic, so extending it for `server.toml` would be an `ovvc-utils` API
change for one consumer. The server may use `ovvc-config` only for path
resolution if that proves useful, and that is not required for the first
slice.

### `ovvc-sdk` (new)

Workspace with one crate, `crates/ovvc-sdk`, moved from the monorepo with its
history. Depends on `ovvc-utils`: `ovvc-core`, `ovvc-control`, `ovvc-ipc`,
`ovvc-remote`.

The daemon stays in `ovvc`. The SDK's E2E test needs the real binary, so it
looks for it in this order:

1. `OVVC_DAEMON_BIN` if set.
2. `ovvc-daemon` on `PATH`.
3. Build it from `OVVC_DAEMON_SRC` (a checkout of the `ovvc` repo).
4. Skip with a printed reason if none is available.

CI checks out `ovvc` as a sibling and sets `OVVC_DAEMON_SRC`, so the real run
stays part of the gate.

## How the repos reference each other

**Path dependencies with a fixed sibling layout** is the recommendation for
this phase:

```
OVVC/
  ovvc/          open-voice-video-chat checkout
  ovvc-utils/    foundation workspace
  ovvc-server/   server workspace
  ovvc-sdk/      SDK workspace
```

From `ovvc/crates/<crate>/Cargo.toml`:

```toml
ovvc-core = { path = "../../../ovvc-utils/crates/ovvc-core" }
```

From `ovvc-server/crates/ovvc-server-core/Cargo.toml`:

```toml
ovvc-core = { path = "../../../ovvc-utils/crates/ovvc-core" }
```

CI reproduces the same layout by checking out each repo to a named path under
the runner's workspace.

**Hosting in this phase.** The three new repos are initialised as local git
repositories, with no remote. CI workflow files are written against the
expected slugs (`connythecreator/ovvc-utils`, `connythecreator/ovvc-server`,
`connythecreator/ovvc-sdk`) but stay inactive until the repos are pushed. The
split is verified locally first, then the remotes are added and the workflows
start running. Nothing in the design depends on a remote existing.

Why not git dependencies now: every cross-repo edit would need a commit and a
push before the daemon could see it, which is the opposite of the current
parallel-agent workflow. The cost of path dependencies is a documented clone
convention, and the cost of git dependencies is a slower inner loop.

**Switch point:** when the repositories are first tagged and the server or SDK
is built by someone who does not have the shared tree, switch the manifests to
git dependencies pinned by `rev`, keep the path layout as an optional local
`[patch]` in `.cargo/config.toml` (gitignored), and record the change in each
README. This design does not do that switch.

## Version pins across repos

`docs/VERSIONS.md` stays in `ovvc` as the single contract document, and
`ovvc/scripts/check-version-pins.sh` stays the single implementation. Per-repo
CI checks out `ovvc` as a sibling and calls that script, so the pins are never
copied into another repo.

The `pins` block gains a third column naming the owning repo:

```
ABI_VERSION=2 ovvc
EVENT_VERSION=2 ovvc-utils
IPC_PROTOCOL=11.8 ovvc-utils
SDK_VERSION=0.1.0 ovvc-sdk
```

The script gains explicit arguments:

```sh
scripts/check-version-pins.sh \
  --doc docs/VERSIONS.md \
  --root ovvc=. \
  --root ovvc-utils=../ovvc-utils \
  --root ovvc-sdk=../ovvc-sdk \
  --root ovvc-server=../ovvc-server \
  [--only <repo>]
```

- With `--only`, only that repo's pins are checked, and only that repo's root
  is required. A missing constant is still a hard failure.
- Without `--only`, every repo in the block needs a root, and any missing root
  or constant fails. The release gate runs this from `ovvc`.

Constants that stay in `ovvc`: `ABI_VERSION` (`ovvc-plugin`). Constants that
move: everything else in the table except `SDK_VERSION`, which moves to
`ovvc-sdk`. The server owns no pinned constant in this slice.

## Server design, first slice

The server is a headless multi-guild guild node plus a relay, built from the
same `ovvc-net::node::NodeHandle` the daemon uses. It does not define a new
protocol.

### Process model

One process, one identity, one relay swarm, and one `NodeHandle` per hosted
guild. Each handle is constructed with `NodeConfig::new(identity, guild_id,
store)` over that guild's store root. The relay swarm uses
`ovvc_net::transport_identity`, so the relay peer id and the guild peer ids pin
the same ed25519 key.

### Data layout

```
<data-dir>/
  server-identity.key
  config.toml
  guilds/
    <guild_hex>/        ovvc-store root for that guild
```

### CLI

```
ovvc-server serve --config <path>
ovvc-server guild create --bundle <dir> --expect-head <event-id>
ovvc-server guild head --bundle <dir>
ovvc-server guild list
ovvc-server guild import --guild <id> --bundle <dir> --expect-head <event-id> [--from <multiaddr>]
ovvc-server identity show
```

**A guild is founded by its human owner, never by the server.**
`Storage::create_guild` makes the calling identity the founder and signs the
`GuildCreated`, `ChannelCreated` and `MemberJoined` events, so a server holding
only `server-identity.key` cannot mint them. `guild create` therefore takes an
owner-produced bundle. It verifies the founder signature, checks that the
server's own author id appears in `Storage::list_members`, verifies that
`Storage::roster_established` is true, and starts hosting. A bundle that does
not name the server is refused, with the server's author id in the message so
the owner can add it. A bundle without the roster marker is refused with the
owner command to run first.

`--expect-head` is required on both import commands. The founder-signed head
proves the bundle is internally complete, but a fresh data directory has no
recorded head, so it cannot tell an old but validly signed bundle from the
current one. The operator takes the head from the owner or another member out
of band, and an import whose signed head differs is refused.

The server never calls `adopt_roster`. Only the founder may sign the marker,
and the server is not the founder. The owner runs `ovvc guild adopt-roster
<guild>` in the daemon before exporting, and the marker travels in the bundle.

The bundle is the same directory format as `guild import` (`GuildSnapshot`
below). In this slice no daemon export command exists, so the owner creates the
guild in the daemon, adds the server, and supplies the guild's store root
directory as the bundle. `identity show` prints the author id and peer id the
owner needs.

`serve` reads the config, opens every listed guild and the relay, then runs
until SIGINT/SIGTERM. `--relay-only` keeps the P2P-only relay behaviour for
users who do not want hosting.

Existing flags (`--listen`, `--identity`) are accepted by `serve`, so the relay
test moves with one argument added. The old top-level invocation without a
subcommand is not kept: it would force a second CLI shape for no benefit.

### Config

`server.toml`, layered over defaults and environment:

```toml
data_dir = "/var/lib/ovvc"
relay = true
relay_listen = ["/ip4/0.0.0.0/tcp/7000"]

[[guilds]]
id = "<hex>"
mode = "hosted"          # hosted | relay-only
listen = ["/ip4/0.0.0.0/tcp/0"]   # optional, default is an ephemeral port
```

Guild directories on disk are the source of truth for what is hosted. The
config may declare a guild, but a missing directory is created empty, not
treated as an error.

**Listen addresses.** `NodeConfig.listen` is passed straight to
`swarm.listen_on`, so one fixed port shared by every guild makes the second
guild fail to bind. Each guild gets its own `listen` list. The default is
ephemeral (`/ip4/0.0.0.0/tcp/0`), and the host records the bound addresses and
prints them at startup. An operator who needs stable ports sets them per
guild. Ports are never derived from a guild index, because adding or removing
a guild would move every later one.

### Guild hosting

`ovvc-server-core::host` owns a `Host` that maps `GuildId` to `NodeHandle` and
starts one per directory under `guilds/`. It exposes:

- `Host::open(data_dir) -> Host`
- `Host::start_guild(guild_id) -> Result<()>`
- `Host::stop_guild(guild_id) -> Result<()>`
- `Host::status() -> Vec<GuildStatus>`

The server is authoritative: it accepts signed events from guild members over
the existing protocol, validates them with `ovvc-core`, and persists them
through `ovvc-store`. The daemon's client facade is not involved.

Authority in this slice means "the server holds a complete, validated replica
and is always available to other members". Admission control and role
enforcement are later slices. The skeleton must not pretend to enforce them,
and the CLI output says so.

**Roster establishment is not optional.** A guild created through
`Storage::create_guild` appends a legacy `MemberJoined`, and
`roster_established_inner` stays false until the founder signs the
`RosterAdopted` marker. Without that marker `membership_gate` runs the node in
unauthenticated mode and logs the "requests are NOT authenticated" warning.
The server must never run a hosted guild in that mode. Both `guild create` and
`guild import` verify `roster_established` after replay and refuse a bundle
where it is false. `Host::open` refuses to start a directory that has no
roster, with an error naming the directory and the missing marker.

### Migration interface

`ovvc-server-core::migration` defines:

```rust
pub struct GuildSnapshot { /* event segment bytes, parity shards, policy */ }

pub trait SnapshotSource {
    fn fetch(&self, guild: GuildId) -> Result<GuildSnapshot>;
}

pub fn import(dir: &Path, snapshot: GuildSnapshot) -> Result<()>;
```

`import` verifies every signature with `ovvc-core`, every content hash with
BLAKE3 and every parity set with `ovvc-erasure`, then writes the assembled log
and index into `guilds/<hex>/`.

First slice: `--bundle <dir>` reads a directory laid out by the server's own
`GuildSnapshot` format, and both `guild create` and `guild import` replay it
through `Storage::import_event`, which is the only existing replay path. No
exporter exists in the daemon, client, CLI or IPC today, and this slice does not
add one. The bundle directory is produced by copying a peer's guild store root
and writing the manifest, with a test helper in `ovvc-server` for the tests.
Parity files are optional in the format. When present they are verified with
`ovvc-erasure`, when absent the import records that parity was not checked.
`--from <multiaddr>` returns a typed `NotImplemented` error that names the peer
and the guild. Live fetch is a later slice.

### Server tests

- Unit: config layering, identity path, store root per guild, bundle import
  (valid, corrupt founder signature, bad parity, bundle without the server in
  the roster), `guild create` refusal when the owner did not add the server.
- Integration: start the real binary, wait for the relay listen line, SIGINT
  and check the clean shutdown (the current `tests/run.rs`, moved).
- Integration: `serve` with one empty guild opens the store root and answers
  the existing `Hello` exchange, then a `Sync` naming the guild and expecting
  an empty `Events` page. No health op is added, because the non-goal is no new
  wire.
- Windows: config and identity tests at minimum.

## SDK design, first slice

The crate moves unchanged in behaviour. The only code changes are dependency
paths, the daemon discovery in `tests/daemon_e2e.rs` described above, and the
version pin script's root list.

## Migration order

1. Set `license = "GPL-3.0-or-later"` in the `ovvc` workspace package table, so
   every crate that inherits it moves with the right licence. Confirm `LICENSE`
   is the GPLv3 text.
2. Create `ovvc-utils` from the current history with
   `git filter-repo --path crates/ovvc-core ... --path vendor/...`.
   Initialise it as a local git repository with no remote. When
   `filter-repo` is unavailable, copy the trees and record the history loss in
   the repo README.
3. Write the `ovvc-utils` workspace manifest, vendor table, scripts and CI.
   Run `cargo check`, the version-pins script and the Windows check.
4. Point the `ovvc` workspace at the sibling crates, remove the moved crates
   from its members list, and delete them. Run the full `ovvc` suite.
5. Create `ovvc-server` from the current `crates/ovvc-server` history. Move the
   relay into `ovvc-server-core`, add the host skeleton, config, CLI and tests.
6. Create `ovvc-sdk` from the current `crates/ovvc-sdk` history. Change the
   tests and manifests, run the real daemon E2E against a sibling `ovvc`
   checkout.
7. Update `docs/ARCHITECTURE.md`, the wiki Architecture page, the root README
   crate table and `docs/VERSIONS.md`.
8. Add cross-repo CI checkouts to all three repos.

Steps 2 and 4 are one atomic landing in `ovvc`. Steps 5 and 6 can run in
parallel once step 4 is green.

## References to repoint

- `fuzz/Cargo.toml` path-depends on `ovvc-core`, `ovvc-ipc`, `ovvc-media`,
  `ovvc-net` and `ovvc-store`. Repoint it at the sibling utils crates. The fuzz
  workspace has its own root, so it also needs the same `[patch.crates-io]`
  table as `ovvc`, pointed at `ovvc-utils/vendor/`.
- `scripts/build-musl.sh` builds `-p ovvc-server`. That step moves to
  `ovvc-server` and the main script drops it.
- `scripts/test-all-infra.sh` runs `cargo test -p ovvc-server --test run`. That
  step moves to `ovvc-server`. The SDK E2E step in the same script gains
  `OVVC_DAEMON_BIN` or `OVVC_DAEMON_SRC`.
- `docs/PACKAGING.md` and the root README name the server binary and the crate
  table. Split the server and SDK sections into their own repos and link them.
- `docs/ARCHITECTURE.md` and the wiki Architecture page carry the crate graph.
  Redraw it around four repos.

## What is left to the builder

- Exact `[workspace.dependencies]` trimming for `ovvc-utils`.
- Whether `ovvc-server-core` is named that or `ovvc-host`. The crate boundary
  is the decision, the name is not.
- The shape of the admin surface beyond the CLI (a local socket is likely, but
  the first slice does not need it).
- The exact `GuildSnapshot` encoding. It should reuse the existing segment and
  shard formats, but the envelope is new.
- Whether the SDK E2E builds the daemon from source or requires
  `OVVC_DAEMON_BIN` in CI. Both are supported, CI picks one.

## Risks

- **History extraction.** `git filter-repo` rewrites commit ids. The new repos
  start with rewritten history, and the original commits remain in `ovvc`.
  Record the source commit in each new repo's first commit message.
- **Patch duplication.** If the vendor trees are copied into more than one
  repo, a security fix must be applied everywhere. This design keeps one copy
  in `ovvc-utils` and points the other repos at it.
- **Path convention.** A wrong sibling layout produces confusing Cargo errors.
  Each README states the expected layout and CI enforces it.
- **Version-pins blind spot.** A per-repo CI run that cannot see the other
  repos must warn, not pass silently. The release gate runs across all repos.
