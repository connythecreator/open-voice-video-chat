#!/usr/bin/env bash
#
# Install the desktop entry and hicolor icons for a development build.
#
#   scripts/install-desktop.sh                 # target/debug/ovvc, then ovvc-gui
#   scripts/install-desktop.sh path/to/ovvc-gui
#   scripts/install-desktop.sh --uninstall
#
# The window sets app_id "ovvc" (Wayland) and StartupWMClass=ovvc-gui (X11), so
# the dock, task manager and icon lookup match on both. Without
# this step a debug run has no installed .desktop file, so Wayland cannot find
# the icon or the "OVVC" name no matter what the window sets.
#
# A dev binary lives under target/, so Exec is written as an absolute path. If
# you move the target directory, run this again.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS="$DATA/applications"
ICONS="$DATA/icons/hicolor"

if [[ "${1:-}" == "--uninstall" ]]; then
    rm -f "$APPS/ovvc.desktop"
    command -v update-desktop-database >/dev/null 2>&1 \
        && update-desktop-database "$APPS" >/dev/null 2>&1 || true
    echo "removed $APPS/ovvc.desktop"
    exit 0
fi

BIN="${1:-}"
if [[ -z "$BIN" ]]; then
    for candidate in \
        "$ROOT/target/debug/ovvc" \
        "$ROOT/target/debug/ovvc-gui" \
        "$ROOT/target/release/ovvc" \
        "$ROOT/target/release/ovvc-gui"; do
        if [[ -x "$candidate" ]]; then
            BIN="$candidate"
            break
        fi
    done
fi
if [[ -z "$BIN" ]]; then
    BIN="ovvc-gui"
fi
if [[ "$BIN" == */* && "$BIN" != /* ]]; then
    BIN="$(cd -- "$(dirname -- "$BIN")" && pwd)/$(basename -- "$BIN")"
fi
EXEC="$BIN"
if [[ "$EXEC" == *" "* ]]; then
    EXEC="\"$EXEC\""
fi

mkdir -p "$APPS"
sed "s|^Exec=.*|Exec=$EXEC|" "$ROOT/packaging/ovvc.desktop" \
    > "$APPS/ovvc.desktop.tmp"
mv "$APPS/ovvc.desktop.tmp" "$APPS/ovvc.desktop"
chmod 644 "$APPS/ovvc.desktop"

for size in 16 24 32 48 64 128 256 512; do
    src="$ROOT/packaging/icons/ovvc-$size.png"
    [[ -f "$src" ]] || continue
    install -Dm644 "$src" "$ICONS/${size}x${size}/apps/ovvc.png"
done
install -Dm644 "$ROOT/packaging/icons/ovvc.svg" "$ICONS/scalable/apps/ovvc.svg"

command -v update-desktop-database >/dev/null 2>&1 \
    && update-desktop-database "$APPS" >/dev/null 2>&1 || true
command -v gtk-update-icon-cache >/dev/null 2>&1 \
    && gtk-update-icon-cache -f -t "$ICONS" >/dev/null 2>&1 || true
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$APPS/ovvc.desktop" || true
fi

echo "desktop: $APPS/ovvc.desktop"
echo "exec:    $BIN"
echo "icons:   $ICONS (16 to 512 px and scalable)"
echo
echo "The window app id is ovvc and StartupWMClass matches it."
echo "Close and reopen the window; the dock and task manager pick up the"
echo "name and icon. Re-run after moving the target directory."
