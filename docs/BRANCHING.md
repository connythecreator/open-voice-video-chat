# Branching and review

`open-voice-video-chat` uses a GitHub Flow model with one protected release
branch and short-lived topic branches. The `ovvc` checkout is the development
and test tree; tested code is moved here through a `sync/<version>` pull
request. This public checkout is the only place that is tagged, packaged and
released. See [VERSIONING.md](VERSIONING.md).

## Branches

| Branch | Lifetime | Purpose |
| --- | --- | --- |
| `main` | permanent | Release-ready code. Protected; every change arrives through a pull request. |
| `sync/<version>` | one PR | Import a tested code tree from `ovvc` (for example `sync/v0.5.0-alpha.1`). |
| `feat/<area>-<slug>` | one PR | A public-facing feature. |
| `fix/<area>-<slug>` | one PR | A bug fix. |
| `security/<slug>` | one PR | A security fix; keep the details out of the public issue until the advisory is ready. |
| `docs/<slug>` | one PR | Documentation and release notes. |
| `chore/<slug>` | one PR | Tooling, CI or dependency work. |
| `release/<major.minor>` | stable line | Created from a stable tag only when a patch/hotfix is needed. Fixes merge here, then back to `main`. |

There is no long-lived `develop` branch: `ovvc` is the integration and test
tree, and `main` is the public release line. Keep topic branches short and
delete them when the pull request merges.

## Pull requests

1. Branch from `main` (or `release/<major.minor>` for a patch on an older
   stable line).
2. Open the pull request using the template. The title must use the semantic
   types configured for the title check (`feat`, `fix`, `build`, `docs`,
   `chore`, `ci`, `perf`, `refactor`, `release`, `security`, `style`, `test`).
3. CI, CodeQL, dependency review and the audit workflows run on the pull
   request. The required checks are the Linux job and the MSRV job; the other
   checks are advisory until they are stable enough to require.
4. Use **squash merge**. The repository is configured for squash only, a
   linear history and automatic branch deletion. Do not force-push `main`.
5. A CODEOWNERS review is requested, but a single-owner repository does not
   require an approval because the author cannot approve their own pull
   request. When a second maintainer joins, raise the required approval count
   to one in the ruleset.

A merge queue is optional. Enable it once there are concurrent pull requests
and the CI suite is fast enough to make batching worthwhile.

## Releases

Release tags are cut from `main`, or from `release/<major.minor>` for a patch
on a stable line. The tag, changelog section, release table and release
workflow are described in [VERSIONING.md](VERSIONING.md). Only a published
GitHub Release triggers the artifact build. Pre-releases are alpha, beta and
RC versions; only a stable release becomes `latest`.

The attach job uses the `release` environment. Add signing keys or other
release secrets to that environment, not to repository secrets, and keep the
required reviewer on it.

## Repository settings

The maintainer-local `github-setup.sh` applies the remote settings that cannot
live in the tree:

* a branch ruleset for `main` and `release/**`: pull request required, linear
  history, no force-push or deletion, conversation resolution, and the required
  CI checks;
* squash-only merges, automatic head-branch deletion, auto-merge and update
  branch;
* labels for `type:`, `area:` and `status:` and the issue forms that use them;
* the `release` environment with a required reviewer;
* Actions read-only default tokens;
* Dependabot alerts and security updates, secret scanning, push protection and
  private vulnerability reporting;
* Discussions for questions and the security advisory link for reports.

## Dependency and security upkeep

Dependabot groups minor and patch Cargo updates, keeps the egui release set
together, groups the Actions updates, and ignores the `dtolnay/rust-toolchain`
ref because that ref names the Rust version used by the MSRV job rather than an
action version. The open-PR limit keeps a weekly sweep reviewable.

The RustSec audit runs when `Cargo.lock` changes, on the weekly schedule and on
demand. A vulnerability that is accepted for the alpha line is listed in
[`.cargo/audit.toml`](../.cargo/audit.toml) with the reason and the upgrade that removes it;
an unlisted advisory still fails the job. Re-review the file whenever libp2p,
hickory or the egui stack moves, and delete the entries that no longer apply.

## GitHub features in use

* Issues with bug and feature forms, labels and milestones.
* Pull requests with a template, CODEOWNERS, required checks, squash merge and
  auto-delete.
* Releases with pre-release/latest flags, generated artifacts and
  `SHA256SUMS`.
* Actions: CI, release, CodeQL, dependency review, RustSec audit and OpenSSF
  Scorecard.
* Dependabot for Cargo and GitHub Actions.
* Security advisories, secret scanning, push protection and a release
  environment for privileged secrets.
* Discussions for support and design questions.
