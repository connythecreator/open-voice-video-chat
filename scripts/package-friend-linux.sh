#!/usr/bin/env bash
#
# Build and stage the Linux x86_64 friend package: the GUI, the daemon and the
# CLI, plus the setup note and the start script.
#
# Usage:
#   scripts/package-friend-linux.sh
#   OVVC_TARGET_DIR=/path/to/target scripts/package-friend-linux.sh
#
# The build output and the package stay under the target directory, so nothing
# binary is committed.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${OVVC_TARGET_DIR:-$ROOT/target}"
PACKAGE="$TARGET/friend-package/ovvc-friend-linux-x86_64"

cd "$ROOT"
CARGO_TARGET_DIR="$TARGET" cargo build --release -p ovvc-gui -p ovvc-daemon -p ovvc-cli

rm -rf "$PACKAGE"
mkdir -p "$PACKAGE/bin"
install -m 0755 "$TARGET/release/ovvc-gui" "$PACKAGE/bin/ovvc-gui"
install -m 0755 "$TARGET/release/ovvc-daemon" "$PACKAGE/bin/ovvc-daemon"
install -m 0755 "$TARGET/release/ovvc" "$PACKAGE/bin/ovvc"
install -m 0644 "$ROOT/packaging/friend/SETUP.md" "$PACKAGE/SETUP.md"
install -m 0755 "$ROOT/packaging/friend/start-ovvc.sh" "$PACKAGE/start-ovvc.sh"
install -m 0755 "$ROOT/packaging/friend/install.sh" "$PACKAGE/install.sh"

(cd "$PACKAGE" && sha256sum \
  bin/ovvc-gui bin/ovvc-daemon bin/ovvc \
  start-ovvc.sh SETUP.md install.sh > SHA256SUMS)

TARBALL="$TARGET/friend-package/ovvc-friend-linux-x86_64.tar.gz"
tar -C "$TARGET/friend-package" -czf "$TARBALL" ovvc-friend-linux-x86_64

echo "package: $PACKAGE"
ls -l "$PACKAGE" "$PACKAGE/bin"
echo "tarball: $TARBALL"
sha256sum "$TARBALL"
