#!/usr/bin/env bash
# Real-display end-to-end proof for the ovvc GUI.
#
# This is the accepted proof of the user's real screen: it drives the window on
# DISPLAY=:0 with real pointer clicks, seeds a dedicated data directory, and
# saves screenshots plus a JSON summary. It is NOT the Xvfb CI harness.
#
#   scripts/ui-e2e/run-real.sh                    # every scenario
#   scripts/ui-e2e/run-real.sh --no-peer          # skip the DM peer
#   scripts/ui-e2e/run-real.sh --scenario scripts/ui-e2e/chat.json
#
# Requirements: a GNOME/Wayland session with XWayland on :0, pyatspi,
# xdotool, wmctrl, xprop and ImageMagick.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

DISPLAY_NUMBER="${OVVC_UI_DISPLAY:-:0}"
OUT="${OVVC_UI_E2E_OUT:-/tmp/opencode/ui-e2e-real}"
APP="${OVVC_GUI_BIN:-$ROOT/target/debug/ovvc}"
SESSION_BUS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=/run/user/$(id -u)/bus}"

mkdir -p "$OUT"
ORIGINAL_A11Y="$(gsettings get org.gnome.desktop.interface toolkit-accessibility 2>/dev/null || echo unknown)"
ORIGINAL_INPUT_FEEDBACK="$(gsettings get org.gnome.desktop.sound input-feedback-sounds 2>/dev/null || echo unknown)"
ORIGINAL_EVENT_SOUNDS="$(gsettings get org.gnome.desktop.sound event-sounds 2>/dev/null || echo unknown)"
ORIGINAL_AUDIBLE_BELL="$(gsettings get org.gnome.desktop.wm.preferences audible-bell 2>/dev/null || echo unknown)"
BELL_ON="$(xset q 2>/dev/null | awk '/bell/{print; exit}')"
restore() {
  if [[ "$ORIGINAL_A11Y" != "unknown" && "$ORIGINAL_A11Y" != "true" ]]; then
    gsettings set org.gnome.desktop.interface toolkit-accessibility "$ORIGINAL_A11Y" || true
  fi
  [[ "$ORIGINAL_INPUT_FEEDBACK" != "unknown" ]] && gsettings set org.gnome.desktop.sound input-feedback-sounds "$ORIGINAL_INPUT_FEEDBACK" || true
  [[ "$ORIGINAL_EVENT_SOUNDS" != "unknown" ]] && gsettings set org.gnome.desktop.sound event-sounds "$ORIGINAL_EVENT_SOUNDS" || true
  [[ "$ORIGINAL_AUDIBLE_BELL" != "unknown" ]] && gsettings set org.gnome.desktop.wm.preferences audible-bell "$ORIGINAL_AUDIBLE_BELL" || true
  if [[ -n "$BELL_ON" && "$BELL_ON" != *off* ]]; then xset b on || true; fi
  cat > "$OUT/sound-restored-external.json" <<EOF
{
  "input-feedback-sounds": "$(gsettings get org.gnome.desktop.sound input-feedback-sounds 2>/dev/null)",
  "event-sounds": "$(gsettings get org.gnome.desktop.sound event-sounds 2>/dev/null)",
  "audible-bell": "$(gsettings get org.gnome.desktop.wm.preferences audible-bell 2>/dev/null)",
  "xset-bell": "$(xset q 2>/dev/null | awk '/bell/{print; exit}')"
}
EOF
}
trap restore EXIT INT TERM

# AccessKit only publishes the tree when toolkit accessibility is on.
gsettings set org.gnome.desktop.interface toolkit-accessibility true
# No OS tones while the harness pilots the real pointer and keyboard.
gsettings set org.gnome.desktop.sound input-feedback-sounds false || true
gsettings set org.gnome.desktop.sound event-sounds false || true
gsettings set org.gnome.desktop.wm.preferences audible-bell false || true
xset b off || true
cat > "$OUT/sound-before.json" <<EOF
{
  "input-feedback-sounds": "$ORIGINAL_INPUT_FEEDBACK",
  "event-sounds": "$ORIGINAL_EVENT_SOUNDS",
  "audible-bell": "$ORIGINAL_AUDIBLE_BELL",
  "xset-bell": "$BELL_ON"
}
EOF

export DBUS_SESSION_BUS_ADDRESS="$SESSION_BUS"
export DISPLAY="$DISPLAY_NUMBER"
export XDG_SESSION_TYPE=x11
export WINIT_UNIX_BACKEND=x11
unset WAYLAND_DISPLAY || true
# The Python driver restores this exact value in its own finally block.
export OVVC_UI_ORIGINAL_A11Y="$ORIGINAL_A11Y"
export OVVC_UI_ORIGINAL_INPUT_FEEDBACK="$ORIGINAL_INPUT_FEEDBACK"
export OVVC_UI_ORIGINAL_EVENT_SOUNDS="$ORIGINAL_EVENT_SOUNDS"
export OVVC_UI_ORIGINAL_AUDIBLE_BELL="$ORIGINAL_AUDIBLE_BELL"

if [[ ! -x "$APP" ]]; then
  echo "missing GUI binary: $APP" >&2
  echo "build it with: cargo build -p ovvc" >&2
  exit 2
fi

ARGS=("--real" "--app" "$APP" "--display" "$DISPLAY_NUMBER" "--out" "$OUT")
if [[ $# -eq 0 ]]; then
  ARGS+=("--all")
else
  ARGS+=("$@")
fi

set +e
python3 "$ROOT/scripts/ui-atspi-e2e.py" "${ARGS[@]}" 2>&1 | tee "$OUT/run.log"
STATUS=${PIPESTATUS[0]}
set -e

echo "exit=$STATUS"
echo "logs and screenshots: $OUT"
exit "$STATUS"
