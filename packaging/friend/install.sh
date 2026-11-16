#!/usr/bin/env bash
#
# Install the ovvc friend build for the current Linux x86_64 user.
# Run this from the extracted package directory. It does not use root and it
# does not touch the message store or the settings directory.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${OVVC_INSTALL_DIR:-$HOME/.local/opt/ovvc-friend}"
BIN_DIR="$HOME/.local/bin"
APPS_DIR="$HOME/.local/share/applications"

say() { printf '%s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

case "${1:-}" in
  "")
    ;;
  -h|--help)
    say "usage: ./install.sh"
    say "installs into ${OVVC_INSTALL_DIR:-$HOME/.local/opt/ovvc-friend}"
    say "set OVVC_INSTALL_DIR to choose another directory"
    exit 0
    ;;
  *)
    fail "unknown option: $1"
    ;;
esac

[ "$(id -u)" -ne 0 ] || fail "run this as your normal user, not as root"
[ "$(uname -s)" = "Linux" ] || fail "this package is Linux only"
case "$(uname -m)" in
  x86_64|amd64) ;;
  *) fail "this package is Linux x86_64 only, not $(uname -m)" ;;
esac

in_wsl=0
if [ -n "${WSL_DISTRO_NAME:-}" ] || grep -qi microsoft /proc/version 2>/dev/null; then
  in_wsl=1
fi

for file in bin/ovvc-gui bin/ovvc-daemon bin/ovvc start-ovvc.sh SETUP.md; do
  [ -f "$SCRIPT_DIR/$file" ] || fail "missing $file; extract the whole tarball first"
done

if [ -f "$SCRIPT_DIR/SHA256SUMS" ]; then
  (cd "$SCRIPT_DIR" && sha256sum -c SHA256SUMS) || fail "package checksum failed"
else
  say "warning: no SHA256SUMS in the package; skipping the internal file check"
fi

CLI_VERSION="$("$SCRIPT_DIR/bin/ovvc" --version 2>/dev/null)" || \
  fail "the CLI cannot run here; the glibc may be older than the build machine"

missing="$(ldd "$SCRIPT_DIR/bin/ovvc-gui" 2>/dev/null | awk '/not found/ {print}' || true)"
if [ -n "$missing" ]; then
  say "warning: unresolved GUI libraries:"
  printf '%s\n' "$missing"
fi

missing_libs=()
for lib in libxkbcommon.so.0 libwayland-client.so.0 libX11.so.6 libEGL.so.1 libGL.so.1 libvulkan.so.1; do
  if ! ldconfig -p 2>/dev/null | grep -q -- "$lib"; then
    missing_libs+=("$lib")
  fi
done
if [ "${#missing_libs[@]}" -gt 0 ]; then
  say "note: the GUI may need these runtime libraries: ${missing_libs[*]}"
  . /etc/os-release 2>/dev/null || true
  case " ${ID:-} ${ID_LIKE:-} " in
    *debian*|*ubuntu*)
      say "  Debian/Ubuntu: sudo apt install libxkbcommon0 libwayland-client0 libx11-6 libxcursor1 libxi6 libxrandr2 libegl1 libgl1 libvulkan1"
      ;;
    *fedora*|*rhel*|*centos*)
      say "  Fedora: sudo dnf install libxkbcommon wayland libX11 libXcursor libXi libXrandr mesa-libEGL mesa-libGL vulkan-loader"
      ;;
    *arch*)
      say "  Arch: sudo pacman -S libxkbcommon wayland libx11 libxcursor libxi libxrandr mesa vulkan-icd-loader"
      ;;
    *)
      say "  install the xkbcommon, Wayland or X11, EGL or GL and Vulkan runtime packages for your distribution"
      ;;
  esac
fi

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
  if [ "$in_wsl" -eq 1 ]; then
    say "note: WSL is detected but no WSLg display is available; use Windows 11 or a WSLg-enabled Windows 10, or an X server"
  else
    say "note: no DISPLAY or WAYLAND_DISPLAY; run from a desktop terminal or use the desktop entry after installing"
  fi
fi

mkdir -p "$INSTALL_DIR/bin" "$BIN_DIR" "$APPS_DIR"
if [ "$(realpath "$SCRIPT_DIR")" != "$(realpath "$INSTALL_DIR")" ]; then
  cp -a "$SCRIPT_DIR/bin/." "$INSTALL_DIR/bin/"
  install -m 0644 "$SCRIPT_DIR/SETUP.md" "$INSTALL_DIR/SETUP.md"
  install -m 0755 "$SCRIPT_DIR/start-ovvc.sh" "$INSTALL_DIR/start-ovvc.sh"
  install -m 0755 "$SCRIPT_DIR/install.sh" "$INSTALL_DIR/install.sh"
  [ -f "$SCRIPT_DIR/SHA256SUMS" ] && install -m 0644 "$SCRIPT_DIR/SHA256SUMS" "$INSTALL_DIR/SHA256SUMS"
fi
chmod 0755 "$INSTALL_DIR/start-ovvc.sh" "$INSTALL_DIR/bin/"*

cat > "$BIN_DIR/ovvc-friend" <<EOF
#!/usr/bin/env bash
exec "$INSTALL_DIR/start-ovvc.sh" "\$@"
EOF
chmod 0755 "$BIN_DIR/ovvc-friend"

cat > "$APPS_DIR/ovvc-friend.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=ovvc
Comment=Peer-to-peer terminal chat
Exec="$INSTALL_DIR/start-ovvc.sh"
Terminal=false
Categories=Network;Chat;InstantMessaging;
Icon=utilities-terminal
EOF
chmod 0644 "$APPS_DIR/ovvc-friend.desktop"

if [ "$in_wsl" -eq 1 ]; then
  if [ -n "${WSL_DISTRO_NAME:-}" ]; then
    WSL_CMD="wsl.exe -d \"$WSL_DISTRO_NAME\" -e bash -lc \"~/.local/bin/ovvc-friend\""
  else
    WSL_CMD="wsl.exe -e bash -lc \"~/.local/bin/ovvc-friend\""
  fi
  win_user="$(cmd.exe /c 'echo %USERNAME%' 2>/dev/null | tr -d '\r\n' || true)"
  win_desktop=""
  if [ -n "$win_user" ]; then
    for candidate in "/mnt/c/Users/$win_user/Desktop" "/mnt/c/Users/$win_user/OneDrive/Desktop"; do
      if [ -d "$candidate" ]; then
        win_desktop="$candidate"
        break
      fi
    done
  fi
  if [ -n "$win_desktop" ]; then
    cat > "$win_desktop/ovvc.cmd" <<EOF
@echo off
$WSL_CMD
EOF
    say "created Windows shortcut: $win_desktop\\ovvc.cmd"
  else
    say "WSL: create a Windows shortcut with: $WSL_CMD"
  fi
  say "WSL: joining a host works outbound. If this WSL machine hosts, forward TCP 41000 from Windows to the WSL address with:"
  say "  netsh interface portproxy add v4tov4 listenport=41000 listenaddress=0.0.0.0 connectport=41000 connectaddress=<WSL-IP>"
  say "or use Tailscale inside WSL."
fi

say ""
say "installed $CLI_VERSION"
say "  app:      $INSTALL_DIR"
say "  launcher: $BIN_DIR/ovvc-friend"
say "  desktop:  $APPS_DIR/ovvc-friend.desktop"
say ""
say "start it with: ovvc-friend"
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) say "note: $BIN_DIR is not on PATH; run $BIN_DIR/ovvc-friend directly or add it to PATH" ;;
esac
say ""
say "Host on first run: choose [ start a commune ], name it, finish, then copy the invite."
say "Friend on first run: choose [ join a friend ] on the commune step and paste the invite."
say "For different networks, the host must forward TCP 41000 and set the public invite address,"
say "or both of you can use Tailscale and put the tailnet address in that field. There is no bundled relay."
say ""
say "The invite is a bearer code, so send it privately. This build is text and DMs only."
say "Data lives in ~/.local/share/ovvc and settings in ~/.config/ovvc."
say "The setup note is at $INSTALL_DIR/SETUP.md"
