#!/usr/bin/env bash
#
# Move the [Unreleased] changelog section onto a concrete version, and update
# the workspace version, the SDK version and its pin.
#
#   scripts/release-bump.sh patch            # 0.5.0 -> 0.5.1
#   scripts/release-bump.sh minor            # 0.5.1 -> 0.6.0
#   scripts/release-bump.sh major            # 0.6.0 -> 1.0.0
#   scripts/release-bump.sh stable           # 0.6.0-rc.1 -> 0.6.0
#   scripts/release-bump.sh 0.6.0-alpha.1    # explicit pre-release
#   scripts/release-bump.sh --summary "..." 0.6.0-beta.1
#   scripts/release-bump.sh --dry-run patch
#
# major/minor/patch produce a stable version. Start a milestone's alpha with
# the explicit pre-release version. The script does not commit or tag; run
# scripts/release-check.sh afterwards.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

fail() {
    echo "release bump failed: $*" >&2
    exit 1
}

DRY_RUN=0
SUMMARY=""
TARGET_ARG=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --dry-run) DRY_RUN=1; shift ;;
        --summary)
            [[ -n "${2:-}" ]] || fail "--summary needs text"
            SUMMARY="$2"
            shift 2
            ;;
        --help | -h)
            sed -n '2,18p' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *)
            [[ -z "$TARGET_ARG" ]] || fail "only one target version is allowed"
            TARGET_ARG="$1"
            shift
            ;;
    esac
done
[[ -n "$TARGET_ARG" ]] || fail "usage: scripts/release-bump.sh [--dry-run] [--summary TEXT] <major|minor|patch|stable|VERSION>"

CURRENT="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ -n "$CURRENT" ]] || fail "cannot read the workspace version from Cargo.toml"
CORE="${CURRENT%%-*}"
IFS=. read -r MAJOR MINOR PATCH <<<"$CORE"

case "$TARGET_ARG" in
    major) TARGET="$((MAJOR + 1)).0.0" ;;
    minor) TARGET="$MAJOR.$((MINOR + 1)).0" ;;
    patch) TARGET="$MAJOR.$MINOR.$((PATCH + 1))" ;;
    stable)
        [[ "$CURRENT" == *-* ]] || fail "$CURRENT is already a stable version"
        TARGET="$CORE"
        ;;
    *) TARGET="$TARGET_ARG" ;;
esac

if [[ ! "$TARGET" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.[0-9]+)?$ ]]; then
    fail "target '$TARGET' must be MAJOR.MINOR.PATCH or -alpha.N/-beta.N/-rc.N"
fi
[[ "$TARGET" != "$CURRENT" ]] || fail "target equals the current version"
if grep -qF "## [$TARGET]" CHANGELOG.md; then
    fail "CHANGELOG.md already has a section for $TARGET"
fi

CHANNEL="stable"
case "$TARGET" in
    *-alpha.*) CHANNEL="alpha" ;;
    *-beta.*) CHANNEL="beta" ;;
    *-rc.*) CHANNEL="rc" ;;
esac

UNRELEASED="$(awk '
    /^## \[Unreleased\]/ { found=1; next }
    found && /^## \[/ { exit }
    found { print }
' CHANGELOG.md)"
if ! grep -qE '^[[:space:]]*[-*] ' <<< "$UNRELEASED"; then
    fail "add the release bullets under [Unreleased] in CHANGELOG.md first"
fi

if [[ -z "$SUMMARY" ]]; then
    SUMMARY="TODO: one-line feature summary"
fi
DATE="$(date +%F)"

echo "release bump: $CURRENT -> $TARGET ($CHANNEL, $DATE)"
echo "  Cargo.toml, Cargo.lock, crates/ovvc-sdk/src/version.rs, docs/VERSIONS.md"
echo "  CHANGELOG.md: [Unreleased] becomes [$TARGET] - $DATE, a new [Unreleased] is added"
echo "  docs/RELEASES.md: new $CHANNEL row"
if [[ "$DRY_RUN" == "1" ]]; then
    echo "dry run: no files changed"
    exit 0
fi

# Workspace version (the first bare version line is [workspace.package]).
sed -i "0,/^version = \".*\"/s//version = \"$TARGET\"/" Cargo.toml

# SDK crate version and the machine-readable pin.
sed -i "s/^pub const SDK_VERSION: &str = \".*\";/pub const SDK_VERSION: \&str = \"$TARGET\";/" \
    crates/ovvc-sdk/src/version.rs
sed -i "s/^SDK_VERSION=.*/SDK_VERSION=$TARGET/" docs/VERSIONS.md

# Turn the unreleased section into the release, and start a fresh one.
awk -v ver="$TARGET" -v date="$DATE" '
    $0 == "## [Unreleased]" && !done {
        print "## [Unreleased]"
        print ""
        print "## [" ver "] - " date
        done = 1
        next
    }
    { print }
' CHANGELOG.md >CHANGELOG.md.new
mv CHANGELOG.md.new CHANGELOG.md

printf '| %s | %s | %s | %s | AppImage, deb, rpm, Arch, MSI |\n' \
    "$TARGET" "$DATE" "$CHANNEL" "$SUMMARY" >>docs/RELEASES.md

# Refresh the lockfile for the new workspace version.
cargo metadata --format-version 1 >/dev/null

echo "bumped to $TARGET"
echo "  1. edit the $TARGET row in docs/RELEASES.md if the summary is still TODO"
echo "  2. run scripts/release-check.sh --notes /tmp/ovvc-$TARGET.md v$TARGET"
echo "  3. commit, tag v$TARGET, and publish the release"
