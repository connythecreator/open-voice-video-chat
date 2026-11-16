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

# The compatibility package is built on Ubuntu 22.04. Anything older than
# glibc 2.35 (Ubuntu 20.04 has 2.31) cannot run it.
REQUIRED_GLIBC="2.35"
REQUIRED_BASELINE="Ubuntu 22.04 or 24.04"

say() { printf '%s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

# True when $1 <= $2, using version sort.
ver_le() {
  [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)" = "$1" ]
}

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

on_windows_drive=0
case "$SCRIPT_DIR" in
  /mnt/[A-Za-z]/*) on_windows_drive=1 ;;
esac

for file in bin/ovvc-gui bin/ovvc-daemon bin/ovvc start-ovvc.sh SETUP.md; do
  [ -f "$SCRIPT_DIR/$file" ] || fail "missing $file; extract the whole tarball first"
done

if [ "$on_windows_drive" -eq 1 ]; then
  say ""
  say "warning: this package is under $SCRIPT_DIR, on a Windows drive."
  say "warning: /mnt/c does not preserve the execute bit, so ./install.sh, ./start-ovvc.sh"
  say "warning: and ./bin/ovvc can fail with permission denied."
  say "warning: extract the tarball in your WSL home and install there instead:"
  say "warning:   cp /mnt/c/Users/<you>/Downloads/ovvc-friend-linux-x86_64.tar.gz ~"
  say "warning:   cd ~ && tar xzf ovvc-friend-linux-x86_64.tar.gz"
  say "warning:   cd ovvc-friend-linux-x86_64 && bash install.sh"
  say "warning: after installing, start ovvc with ~/.local/bin/ovvc-friend,"
  say "warning: not ./start-ovvc.sh in the folder on the Windows drive."
  say "warning: this installer will copy the files into $INSTALL_DIR,"
  say "warning: where the execute bit is set correctly, and then check them there."
  say ""
fi

sys_glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}' || true)"
if [ -n "$sys_glibc" ] && ! ver_le "$REQUIRED_GLIBC" "$sys_glibc"; then
  say "error: this package needs glibc $REQUIRED_GLIBC or newer."
  say "  this system has glibc $sys_glibc."
  say "  the baseline is $REQUIRED_BASELINE."
  # Show the loader's own message, but only from a copy we can execute. On
  # /mnt/c the source is not executable and the install copy is checked later.
  if [ -x "$SCRIPT_DIR/bin/ovvc" ]; then
    pre_error="$("$SCRIPT_DIR/bin/ovvc" --version 2>&1 || true)"
    if [ -n "$pre_error" ]; then
      say "  loader: $pre_error"
      pre_missing="$(printf '%s\n' "$pre_error" \
        | grep -o 'GLIBC_[0-9][0-9.]*' \
        | sed 's/^GLIBC_//' \
        | sort -Vu | tail -n 1 || true)"
      if [ -n "$pre_missing" ]; then
        say "  missing GLIBC version: $pre_missing"
      fi
    fi
  fi
  say "  Ubuntu 20.04 has glibc 2.31, so it cannot run this package;"
  say "  use WSL Ubuntu 22.04 or 24.04, or a newer distribution."
  exit 1
fi

if [ -f "$SCRIPT_DIR/SHA256SUMS" ]; then
  (cd "$SCRIPT_DIR" && sha256sum -c SHA256SUMS) || fail "package checksum failed"
else
  say "warning: no SHA256SUMS in the package; skipping the internal file check"
fi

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
  cp -f "$SCRIPT_DIR/bin/"* "$INSTALL_DIR/bin/"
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

# Check the installed copy, not the extracted one: on /mnt/c the source binary
# can fail with permission denied even though the copy in the WSL home is fine.
CLI_VERSION=""
if cli_error="$("$INSTALL_DIR/bin/ovvc" --version 2>&1)"; then
  cli_ok=1
else
  cli_ok=0
fi
missing_glibc="$(printf '%s\n' "$cli_error" \
  | grep -o 'GLIBC_[0-9][0-9.]*' \
  | sed 's/^GLIBC_//' \
  | sort -Vu | tail -n 1 || true)"

if [ "$cli_ok" -eq 0 ]; then
  say ""
  say "error: the installed CLI cannot run on this system."
  say "  command: $INSTALL_DIR/bin/ovvc --version"
  say "  loader:  $cli_error"
  if [ -n "$missing_glibc" ]; then
    say "  missing GLIBC version: $missing_glibc"
  fi
  say "  this package is built on Ubuntu 22.04 and needs glibc $REQUIRED_GLIBC or newer."
  say "  the baseline is $REQUIRED_BASELINE."
  say "  this system reports glibc ${sys_glibc:-unknown}."
  say "  Ubuntu 20.04 has glibc 2.31 and cannot run this package;"
  say "  use WSL Ubuntu 22.04 or 24.04, or a newer distribution."
  exit 1
fi
CLI_VERSION="$(printf '%s\n' "$cli_error" | grep -E '^ovvc ' | tail -n 1 || true)"
[ -n "$CLI_VERSION" ] || CLI_VERSION="$cli_error"
if [ -n "$missing_glibc" ]; then
  say ""
  say "warning: the installed CLI started, but the loader reported missing glibc symbols."
  say "  missing GLIBC version: $missing_glibc"
  say "  this package needs glibc $REQUIRED_GLIBC or newer ($REQUIRED_BASELINE),"
  say "  and the GUI will not start on this system; install on Ubuntu 22.04 or 24.04."
fi

if [ "$in_wsl" -eq 1 ]; then
  say "WSL: start ovvc with ~/.local/bin/ovvc-friend (the Windows shortcut runs the same path)."
  if [ "$on_windows_drive" -eq 1 ]; then
    say "WSL: this package was extracted on a Windows drive; do not use ./start-ovvc.sh"
    say "WSL: from that folder, use the installed launcher above instead."
  fi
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
