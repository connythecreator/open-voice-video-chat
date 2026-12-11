#!/usr/bin/env bash
#
# Build a portable AppImage for manual testing.
#
#   scripts/build-appimage.sh
#   OVVC_BIN_DIR=/path/to/release scripts/build-appimage.sh
#
# Produces dist/ovvc-<version>-x86_64.AppImage. The AppImage bundles the five
# binaries, the brand icons and the desktop entry. It does not bundle the
# desktop's graphics stack: the GUI still needs the host's Wayland/X11, Vulkan
# or GL and xkbcommon, and the tray needs DBus. A modern desktop has those.
#
# appimagetool is not vendored. Set OVVC_APPIMAGETOOL, or let the script fetch
# the continuous build into a cache directory. FUSE is not required at build
# time: appimagetool is run with --appimage-extract-and-run.
#
# No signing. A release AppImage must be signed separately (see
# scripts/sign-release.sh).

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BIN_DIR="${OVVC_BIN_DIR:-/home/conleth/.cache/ovvc-manual-target/release}"
OUT_DIR="${OVVC_APPIMAGE_OUT:-$ROOT/dist}"
TOOL="${OVVC_APPIMAGETOOL:-${XDG_CACHE_HOME:-$HOME/.cache}/ovvc-tools/appimagetool}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ -n "$VERSION" ]] || { echo "cannot read the workspace version" >&2; exit 1; }

for b in ovvc ovvc-daemon ovvc-gui ovvc-tui ovvc-irc; do
    [[ -x "$BIN_DIR/$b" ]] || { echo "missing $BIN_DIR/$b (build release first)" >&2; exit 1; }
done

if ! command -v mksquashfs >/dev/null; then
    echo "mksquashfs is required (squashfs-tools)" >&2
    exit 1
fi

if [[ ! -x "$TOOL" ]]; then
    mkdir -p "$(dirname "$TOOL")"
    echo "fetching appimagetool to $TOOL"
    curl -L -sS -o "$TOOL" \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x "$TOOL"
fi

APPDIR="$OUT_DIR/appimage/OVVC.AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/icons/hicolor/scalable/apps"

for b in ovvc ovvc-daemon ovvc-gui ovvc-tui ovvc-irc; do
    install -Dm755 "$BIN_DIR/$b" "$APPDIR/usr/bin/$b"
    [ -x "$APPDIR/usr/bin/$b" ] && command -v strip >/dev/null && strip --strip-unneeded "$APPDIR/usr/bin/$b" 2>/dev/null || true
done

for size in 16 24 32 48 64 128 256 512; do
    src="packaging/icons/ovvc-${size}.png"
    [[ -f "$src" ]] || continue
    install -Dm644 "$src" "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps/ovvc.png"
done
install -Dm644 packaging/icons/ovvc.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/ovvc.svg"
install -Dm644 packaging/icons/ovvc-256.png "$APPDIR/ovvc.png"
install -Dm644 packaging/ovvc.desktop "$APPDIR/ovvc.desktop"

cat >"$APPDIR/AppRun" <<'APPRUN'
#!/bin/sh
# One AppImage, five entry points. The GUI is the default.
HERE="$(dirname "$(readlink -f "$0")")"
case "${1:-}" in
    cli)    shift; exec "$HERE/usr/bin/ovvc" "$@" ;;
    daemon) shift; exec "$HERE/usr/bin/ovvc-daemon" "$@" ;;
    tui)    shift; exec "$HERE/usr/bin/ovvc-tui" "$@" ;;
    irc)    shift; exec "$HERE/usr/bin/ovvc-irc" "$@" ;;
    *)      exec "$HERE/usr/bin/ovvc-gui" "$@" ;;
esac
APPRUN
chmod +x "$APPDIR/AppRun"

mkdir -p "$OUT_DIR"
OUT="$OUT_DIR/ovvc-${VERSION}-x86_64.AppImage"
rm -f "$OUT"
ARCH=x86_64 "$TOOL" --appimage-extract-and-run "$APPDIR" "$OUT"
chmod +x "$OUT"
echo
echo "built $OUT"
echo "  run the GUI:      $OUT"
echo "  run the CLI:      $OUT --appimage-extract-and-run cli --version"
echo "  run the daemon:   $OUT --appimage-extract-and-run daemon --help"
