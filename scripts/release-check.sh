#!/usr/bin/env bash
#
# Verify that a release tag names a complete, dated, internally consistent
# feature set.
#
#   scripts/release-check.sh v0.5.0-alpha.1
#   scripts/release-check.sh --notes /tmp/notes.md v0.5.0-beta.1
#   OVVC_RELEASE_ALLOW_DIRTY=1 scripts/release-check.sh v0.5.0-rc.1
#
# The tag may be omitted in CI, where GITHUB_REF_NAME is the release tag. The
# release workflow runs this before it builds anything. --notes writes the
# CHANGELOG section to a file for the GitHub Release body.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

fail() {
    echo "release check failed: $*" >&2
    exit 1
}

NOTES=""
if [[ "${1:-}" == "--notes" ]]; then
    [[ -n "${2:-}" ]] || fail "--notes needs a file"
    NOTES="$2"
    shift 2
fi

TAGR="${1:-${GITHUB_REF_NAME:-}}"
if [[ -z "$TAGR" ]]; then
    TAGR="$(git describe --tags --exact-match 2>/dev/null || true)"
fi
[[ -n "$TAGR" ]] || fail "no tag given; use scripts/release-check.sh v<version>"
[[ "$TAGR" == v* ]] || fail "release tag must start with v: $TAGR"
VERSION="${TAGR#v}"

# SemVer 0.y.z plus the three supported pre-release channels.
if [[ ! "$VERSION" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.[0-9]+)?$ ]]; then
    fail "version '$VERSION' must be MAJOR.MINOR.PATCH or -alpha.N/-beta.N/-rc.N"
fi
CHANNEL="stable"
case "$VERSION" in
    *-alpha.*) CHANNEL="alpha" ;;
    *-beta.*) CHANNEL="beta" ;;
    *-rc.*) CHANNEL="rc" ;;
esac

[[ -f Cargo.toml ]] || fail "Cargo.toml is missing"
[[ -f CHANGELOG.md ]] || fail "CHANGELOG.md is missing"
[[ -f docs/VERSIONS.md ]] || fail "docs/VERSIONS.md is missing"
[[ -f docs/RELEASES.md ]] || fail "docs/RELEASES.md is missing"

CARGO_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ "$CARGO_VERSION" == "$VERSION" ]] \
    || fail "Cargo.toml version '$CARGO_VERSION' does not match the tag '$VERSION'"

SDK_VERSION="$(sed -n 's/.*pub const SDK_VERSION: &str = "\(.*\)";/\1/p' \
    crates/ovvc-sdk/src/version.rs | head -1)"
[[ "$SDK_VERSION" == "$VERSION" ]] \
    || fail "SDK_VERSION '$SDK_VERSION' does not match the tag '$VERSION'"

VERSION_RE="${VERSION//./\\.}"
if ! grep -qE "^## \\[$VERSION_RE\\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md; then
    fail "CHANGELOG.md has no dated section '## [$VERSION] - YYYY-MM-DD'"
fi

SECTION="$(awk -v ver="$VERSION" '
    index($0, "## [" ver "]") == 1 { found=1; next }
    found && index($0, "## [") == 1 { exit }
    found { print }
' CHANGELOG.md)"
if ! grep -qE '^[[:space:]]*[-*] ' <<< "$SECTION"; then
    fail "CHANGELOG.md section [$VERSION] has no feature bullets"
fi

ROW="$(grep -F "| $VERSION |" docs/RELEASES.md | head -1 || true)"
[[ -n "$ROW" ]] || fail "docs/RELEASES.md has no row for $VERSION"
[[ "$ROW" != *TODO* ]] || fail "docs/RELEASES.md row for $VERSION still has TODO"
case "$CHANNEL" in
    alpha | beta | rc)
        [[ "$ROW" == *"| $CHANNEL |"* ]] \
            || fail "docs/RELEASES.md row for $VERSION is not marked $CHANNEL"
        ;;
    stable)
        [[ "$ROW" == *"| stable |"* ]] \
            || fail "docs/RELEASES.md row for $VERSION is not marked stable"
        ;;
esac

bash scripts/check-version-pins.sh >/dev/null \
    || fail "the version pins in docs/VERSIONS.md do not match the code"

cargo metadata --locked --format-version 1 >/dev/null 2>&1 \
    || fail "Cargo.lock is stale or cannot resolve"

if [[ "${OVVC_RELEASE_ALLOW_DIRTY:-}" != "1" ]]; then
    if [[ -n "$(git status --porcelain)" ]]; then
        fail "working tree is dirty; commit the release first (or set OVVC_RELEASE_ALLOW_DIRTY=1)"
    fi
fi

# A lightweight tag is still a release tag, but the policy asks for annotated
# tags. If the tag object was not fetched, leave the check to the maintainer.
TAG_TYPE="$(git cat-file -t "$TAGR" 2>/dev/null || true)"
if [[ "$TAG_TYPE" == "commit" ]]; then
    fail "$TAGR is a lightweight tag; use an annotated tag"
fi

if [[ -n "$NOTES" ]]; then
    printf '%s\n' "$SECTION" >"$NOTES"
fi

echo "release check passed: $TAGR ($CHANNEL)"
