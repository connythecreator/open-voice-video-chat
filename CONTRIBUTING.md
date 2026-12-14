# Contributing to ovvc

Thanks for taking the time to work on ovvc. The project is pre-1.0, so the wire
formats and the internal crate boundaries can still move, but the rules below
keep a change reviewable and keep a release build honest.

By taking part you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Before you start

* Search the existing issues and pull requests before opening a new one.
* For a large change, open an issue first and describe the problem, the
  proposed shape and the tests you expect to add. Use the bug report or feature
  request form.
* Do not include a local notes file, a design export, a build directory, a test
  artifact or a machine-specific script in a pull request. The `.gitignore`
  covers the usual names, and `*.local.md` is deliberately reserved for notes
  that live outside the repository.
* Report a security problem privately, following [SECURITY.md](SECURITY.md).
  Do not open a public issue for a vulnerability.
* By submitting a contribution you accept the license terms at the end of this
  file.

## Branches and pull requests

The branch and release model is documented in [docs/BRANCHING.md](docs/BRANCHING.md).

* `main` is protected. Every change arrives through a pull request.
* Branch from `main`, or from `release/<major.minor>` for a patch on an older
  stable line. Use a short-lived topic branch: `feat/<area>-<slug>`,
  `fix/<area>-<slug>`, `security/<slug>`, `docs/<slug>` or `chore/<slug>`.
* A tested code tree from the integration checkout arrives through a
  `sync/<version>` pull request. Do not open a feature pull request from a
  long-lived `develop` branch; there is none.
* Use the pull request template and a semantic title. The configured title
  types are `feat`, `fix`, `docs`, `chore`, `ci`, `release`, `security`,
  `refactor` and `test`.
* The required checks are **Linux, fmt, check, clippy and tests** and
  **Minimum supported Rust version**. CodeQL, dependency review, the audit and
  the other advisory checks should be green, but they are not merge blockers
  until they are stable enough to require.
* Keep a pull request focused. A cleanup, a wire change and a new feature are
  easier to review as separate changes.
* The repository uses **squash merge** with linear history and automatic
  deletion of the head branch. Do not force-push `main`.

## Build and test

The workspace needs Rust 1.95 or newer and the system packages listed in the
[README](README.md). The default build includes the V4L2 camera and needs
libclang; use `--no-default-features --features all` when libclang is not
available.

```sh
cargo build --workspace
cargo fmt
cargo clippy --workspace --all-targets --locked -- -D warnings
OVVC_NET_ALLOW_LOCAL=1 cargo test --workspace --locked -- --test-threads=1
```

The daemon and media tests start real processes and real libp2p links, so the
suite is run single-threaded. `OVVC_NET_ALLOW_LOCAL=1` lets those local test
peers through the address policy. Some GUI, tray, notification and live-audio
tests also need a display server, DBus, Vulkan and the audio development
headers; skip only the suites the host cannot run, and say what you skipped.

Maintainer-only end-to-end, physical-hardware, UI-parity and design tooling
lives outside this repository. It is not part of the contribution surface, and
a change that needs it is verified by the maintainer before merge. Keep tests
that can run in the public tree; do not add a wrapper that depends on a local
rig.

## Style

* Keep the existing crate boundaries. A frontend should not reach around
  `ovvc-client` or `ovvc-remote`, and a transport should not own durable state.
* Prefer a typed error over a string, and classify a new error where the
  existing `Diagnostic` and `ErrorClass` path expects it.
* Add a test at the layer where the behaviour lives. A storage rule belongs in
  `ovvc-core` or `ovvc-store`, a wire rule belongs beside the codec, and a
  real-process path belongs in the daemon integration tests.
* Do not weaken an assertion to make a flaky test pass. Fix the timing, the
  isolation or the missing event instead.
* Format the files you touch. The historical tree is not rustfmt-clean in every
  crate; the CI fmt gate covers the changed files, so a whole-workspace format
  pass should be its own commit.
* Keep a public comment accurate. If a private note is referenced, move the
  useful content into `docs/` and remove the private reference.

## Platform changes

Linux is the supported platform. Windows builds and has native audio, camera
and screen-capture backends, but its runtime is experimental.

* Prefer portable code over a `#[cfg]` wall. Gate only what is genuinely
  platform-specific, and name the reason and the follow-up in a comment.
* Build local IPC on `ovvc_ipc::Endpoint`, `resolve_endpoint` and
  `require_supported`, not on raw socket paths.
* A platform change needs a test at its layer. Where behaviour differs by
  target, add a host-independent unit test for the decision logic and a
  target-gated test where one can run.
* Do not change the Unix path while adding Windows support. The socket
  permissions, the peer uid check, socket removal and the discovery record are
  part of the contract.
* Do not claim runtime verification that has not run on the target host. Update
  the platform status in [README.md](README.md) and
  [docs/ROADMAP.md](docs/ROADMAP.md) when a gap closes or opens.

## Wire format changes

ovvc refuses an incompatible peer at the boundary instead of misreading a
frame. When you change a wire shape:

* Bump the version for the surface you changed, and follow the rule documented
  in [docs/PROTOCOL.md](docs/PROTOCOL.md) and
  [docs/VERSIONS.md](docs/VERSIONS.md).
* Add a test that an older frame is refused, or that the migration path still
  reads the old shape.
* Update the version summary in `docs/PROTOCOL.md`, the pinned values in
  `docs/VERSIONS.md` and the relevant crate documentation.
* If the change affects voice or video, update `docs/MEDIA.md` as well.

## Commit messages

* Write a short imperative commit subject, then explain the reason in the body
  when the change is not obvious.
* Keep tool output, agent names and worktree paths out of the message.
* Describe the verification you actually ran. A unit test run is useful, and a
  real process run is better for a path that crosses a socket or a peer link.

## License

ovvc is licensed under **GPL-3.0-only**. Unless you explicitly state otherwise,
any contribution you intentionally submit for inclusion in this project is
accepted under GPL-3.0-only, as described in the [README](README.md) and the
[license history](LICENSES/README.md). You keep the copyright in your
contribution.
