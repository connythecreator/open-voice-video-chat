# Versioning and releases

OVVC uses [Semantic Versioning 2.0.0](https://semver.org/). The project is
pre-1.0, so the minor version is the feature milestone and a breaking change may
land in a minor release. Every release is a concrete, dated feature set: the
`CHANGELOG.md` section is the authoritative list, the `docs/RELEASES.md` row is
the one-line index, and the GitHub Release carries the same notes.

## Repository and tooling flow

Code is developed and tested in the `ovvc` checkout. When the gate is green,
the tested code moves to the `open-voice-video-chat` release checkout through a
`sync/<version>` branch and pull request; only that public checkout is tagged,
packaged and released. See [BRANCHING.md](BRANCHING.md) for the branch and
review model. Release automation is maintainer-local and deliberately
untracked: `release-check.sh` and `release-bump.sh` live outside the repository
(for example in the local archive), and the release workflow repeats their
checks inline so the pipeline does not depend on a tracked script. Run the
local tools from the release checkout, or set `OVVC_REPO` to its path.

## Version form

```text
MAJOR.MINOR.PATCH[-alpha.N | -beta.N | -rc.N]
```

Examples: `0.5.0-alpha.1`, `0.5.0-alpha.2`, `0.5.0-beta.1`, `0.5.0-rc.1`,
`0.5.0`, then `0.6.0-alpha.1`. A release tag always names the full
`MAJOR.MINOR.PATCH`; a pre-release suffix is attached to the version it will
become.

## Major, minor and patch

| Bump | When | Example |
| --- | --- | --- |
| MAJOR | Incompatible public API, on-disk format, wire format or documented behaviour. Pre-1.0 this is reserved for the 1.0 line and later. | `0.6.0` → `1.0.0` |
| MINOR | New backward-compatible features. Pre-1.0 a minor may still break a wire or data format when the changelog says so; it is the feature milestone. | `0.5.1` → `0.6.0` |
| PATCH | Backward-compatible fixes only: no new features and no wire or data changes. | `0.5.0` → `0.5.1` |

The full three-part version is mandatory even when a part is zero (`0.5.0`,
`1.0.0`). Pre-releases are the same `X.Y.Z` that will eventually be released:
`0.5.0-alpha.1` and `0.5.0-beta.1` both lead to `0.5.0`. A patch release of a
stable line is `0.5.1`; the next feature milestone is `0.6.0-alpha.1`.

The bump commands are (the scripts are maintainer-local and not tracked):

```sh
release-bump.sh patch            # 0.5.0 -> 0.5.1
release-bump.sh minor            # 0.5.1 -> 0.6.0
release-bump.sh major            # 0.6.0 -> 1.0.0
release-bump.sh stable           # 0.6.0-rc.1 -> 0.6.0
release-bump.sh 0.6.0-alpha.1    # explicit pre-release
release-bump.sh 0.6.0-beta.1
release-bump.sh 0.6.0-rc.1
```

`major`, `minor` and `patch` produce a stable version. Start the next
milestone's alpha explicitly with the full pre-release version.

* `alpha.N` is an early preview. Features may be incomplete, wire or on-disk
  formats may change, and testers should expect breakage. It is not supported
  beyond bug reports.
* `beta.N` is feature-frozen for its milestone. No new user-facing features;
  only bug, security and compatibility fixes. Wire, data and upgrade notes are
  required in the changelog before the first beta.
* `rc.N` is code-frozen. Only release blockers and security fixes; no feature or
  wire changes. The final release is the same tree without the suffix.
* A version without a suffix is stable. Stable releases are the only ones
  marked `latest` and the only ones with a support commitment.

`alpha`, `beta` and `rc` are pre-releases. SemVer orders them
`alpha.N < beta.N < rc.N < the final release`, and an increasing `N` always wins
within a channel. A published version is never reused or rebuilt: publish a new
`N` (or a `+build.N` metadata for an internal, unpublished reproducibility run).

## Channels and flags

| Channel | Example | GitHub Release | `latest` | Support |
| --- | --- | --- | --- | --- |
| alpha | `0.5.0-alpha.2` | pre-release | no | bug reports only |
| beta | `0.5.0-beta.1` | pre-release | no | bug and security fixes |
| rc | `0.5.0-rc.1` | pre-release | no | blockers only |
| stable | `0.5.0` | release | yes | current stable line |

Pre-1.0, only the current milestone and the latest stable line are supported.
Security fixes may be backported to the latest stable; feature backports are
not promised. A release branch (`release/0.5`) is cut from the stable tag only
when a hotfix is needed.

## The per-version feature set

A version is not releasable until all of these exist and agree:

1. A dated `## [<version>] - YYYY-MM-DD` section in `CHANGELOG.md`, following
   Keep a Changelog. It lists every user-visible change under `Added`,
   `Changed`, `Deprecated`, `Removed`, `Fixed` or `Security`, plus the known
   limits and any upgrade or wire/format note. An empty section is refused.
2. A row in `docs/RELEASES.md` with the version, date, channel, a one-line
   feature summary and the artifacts. `TODO` in the row is refused.
3. A GitHub Release whose body is that changelog section (use
   `release-check.sh --notes FILE v<version>`).

During development, add entries under `## [Unreleased]`. At the release
commit, rename that heading to the version and date and add a fresh
`Unreleased`. Do not edit a released section afterwards; correct it in the next
version instead.

The freeze rules are concrete:

* alpha: features and changelog entries may still be added.
* beta: the changelog is feature-complete at `beta.1`; later betas add only
  fixes.
* rc: the changelog is frozen; later rcs add only blockers.

## Tags, artifacts and the release pipeline

* Tags are annotated and named `v<version>` (for example
  `v0.5.0-alpha.1`). A tag is immutable: never move or delete one after
  publication.
* `release-check.sh v<version>` must pass before the tag is pushed. It checks
  the tag/version match, the pre-release shape, `SDK_VERSION`, the dated
  changelog section and its bullets, the release-table row and channel, the
  version pins, the lockfile, and a clean tree.
* `.github/workflows/release.yml` runs only when a GitHub Release is
  **published**. Its verify job repeats the checks inline, then builds one
  Linux binary and one Windows binary from the tag and produces:
  * `ovvc-<version>-x86_64.AppImage`
  * `ovvc_<version>_amd64.deb`
  * `ovvc-<version>-1.x86_64.rpm`
  * `ovvc-<version>-1-x86_64.pkg.tar.zst`
  * `ovvc-<version>-x64.msi`
  * `SHA256SUMS`
* nFPM molds the internal package version: deb/rpm use `0.5.0~alpha.1`, Arch
  uses `0.5.0.alpha.1`, and the MSI uses the numeric `0.5.0` with a per-user
  install. The asset filename keeps the raw tag version.
* Pre-release releases are flagged as such and never become `latest`; the
  stable release does.

## Release runbook

1. Finish the feature set and add every user-visible change under
   `[Unreleased]` in `CHANGELOG.md`.
2. Run `release-bump.sh --summary "<one-line feature summary>" <version>`.
   Use `major`, `minor`, `patch`, `stable`, or an explicit pre-release version
   such as `0.6.0-alpha.1`. It bumps `Cargo.toml` and `Cargo.lock`, updates
   `SDK_VERSION` and the `docs/VERSIONS.md` pin, moves `[Unreleased]` to the
   dated version, starts a fresh `[Unreleased]`, and appends the release row.
3. Review the new `CHANGELOG.md` section and the `docs/RELEASES.md` row; replace
   a `TODO` summary.
4. Run the gate
   (`OVVC_NET_ALLOW_LOCAL=1 cargo test --workspace --locked -- --test-threads=1`)
   and `release-check.sh --notes /tmp/ovvc-<version>.md v<version>`.
5. Commit the release. Create the annotated tag:
   `git tag -a v<version> -m "OVVC <version>"`.
6. Create the GitHub Release as a draft, paste the notes file, mark it
   pre-release for alpha/beta/rc, and publish it. Publishing triggers the
   artifact pipeline, which verifies and attaches the packages.
7. Only a stable release is marked `latest`; keep `alpha`, `beta` and `rc`
   pre-releases out of the update channel.

## Version pin checks

Protocol, format and SDK versions stay in `docs/VERSIONS.md` and are checked by
`scripts/check-version-pins.sh`. A shape change without a version bump is a
review failure even when the script cannot detect it. At a stable release the
public wire strings are release-aligned; numeric counters keep their own
sequence.
