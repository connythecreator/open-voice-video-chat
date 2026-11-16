#!/usr/bin/env bash
#
# Build the Linux x86_64 friend package inside Ubuntu 22.04, so the release
# binaries need at most glibc 2.35. That baseline runs on WSL Ubuntu 22.04 and
# on Ubuntu 24.04. The host machine is not used for the build, so its newer
# glibc cannot leak into the binaries.
#
# Usage:
#   scripts/package-friend-glibc235.sh
#
# Optional environment:
#   OVVC_GLIBC_IMAGE        build image (default ubuntu:22.04)
#   OVVC_GLIBC_TARGET_DIR   cargo target and package directory
#                           (default <worktree>/target/friend-glibc235)
#   OVVC_RUST_VERSION       rustup toolchain (default 1.100.0; the locked egui
#                           0.37 stack needs rustc 1.95 or newer)
#
# Everything is written under the target directory, so nothing binary is
# committed. The script re-executes itself inside Docker for the real build.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${OVVC_GLIBC_IMAGE:-ubuntu:22.04}"
RUST_VERSION="${OVVC_RUST_VERSION:-1.100.0}"
TARGET_ROOT="${OVVC_GLIBC_TARGET_DIR:-$ROOT/target/friend-glibc235}"

say() { printf '%s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

# True when $1 <= $2, using version sort.
ver_le() {
  [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)" = "$1" ]
}

# ---------------------------------------------------------------------------
# Inside the Ubuntu 22.04 container.
# ---------------------------------------------------------------------------
if [ "${OVVC_IN_GLIBC_CONTAINER:-0}" = "1" ]; then
  BASELINE="2.35"
  say "== Ubuntu container =="
  . /etc/os-release
  say "distro: ${PRETTY_NAME:-unknown}"
  say "glibc:  $(ldd --version | head -n 1)"

  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    cmake \
    curl \
    pkg-config \
    libx11-dev \
    libxcursor-dev \
    libxi-dev \
    libxrandr-dev \
    libxkbcommon-dev \
    libwayland-dev \
    libegl1-mesa-dev \
    libgl1-mesa-dev \
    libvulkan-dev

  export CARGO_HOME="$TARGET_ROOT/.cargo"
  export RUSTUP_HOME="$TARGET_ROOT/.rustup"
  export CARGO_TARGET_DIR="$TARGET_ROOT/target"
  mkdir -p "$CARGO_HOME" "$RUSTUP_HOME" "$CARGO_TARGET_DIR"

  if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
      sh -s -- -y --profile minimal --no-modify-path --default-toolchain "$RUST_VERSION"
  fi
  # shellcheck disable=SC1091
  . "$CARGO_HOME/env"
  if ! rustup toolchain list | grep -q "^$RUST_VERSION"; then
    rustup toolchain install "$RUST_VERSION" --profile minimal
  fi
  rustup default "$RUST_VERSION" >/dev/null

  say ""
  say "== toolchain =="
  rustc --version
  cargo --version
  case "$(rustc --version)" in
    *"$RUST_VERSION"*) ;;
    *) fail "expected rustc $RUST_VERSION, got $(rustc --version)" ;;
  esac

  say ""
  say "== build =="
  cd /work
  cargo build --release --locked -p ovvc-gui -p ovvc-daemon -p ovvc-cli

  say ""
  say "== stage package =="
  PACKAGE_ROOT="$TARGET_ROOT/friend-package"
  PACKAGE="$PACKAGE_ROOT/ovvc-friend-linux-x86_64"
  rm -rf "$PACKAGE"
  mkdir -p "$PACKAGE/bin"
  install -m 0755 "$CARGO_TARGET_DIR/release/ovvc-gui" "$PACKAGE/bin/ovvc-gui"
  install -m 0755 "$CARGO_TARGET_DIR/release/ovvc-daemon" "$PACKAGE/bin/ovvc-daemon"
  install -m 0755 "$CARGO_TARGET_DIR/release/ovvc" "$PACKAGE/bin/ovvc"
  install -m 0644 /work/packaging/friend/SETUP.md "$PACKAGE/SETUP.md"
  install -m 0755 /work/packaging/friend/start-ovvc.sh "$PACKAGE/start-ovvc.sh"
  install -m 0755 /work/packaging/friend/install.sh "$PACKAGE/install.sh"

  (cd "$PACKAGE" && sha256sum \
    bin/ovvc-gui bin/ovvc-daemon bin/ovvc \
    start-ovvc.sh SETUP.md install.sh > SHA256SUMS)

  TARBALL="$PACKAGE_ROOT/ovvc-friend-linux-x86_64.tar.gz"
  tar -C "$PACKAGE_ROOT" -czf "$TARBALL" ovvc-friend-linux-x86_64

  say ""
  say "== glibc symbol check =="
  for bin in ovvc-gui ovvc-daemon ovvc; do
    max_glibc="$(objdump -T "$PACKAGE/bin/$bin" \
      | grep -o 'GLIBC_[0-9][0-9.]*' \
      | sed 's/^GLIBC_//' \
      | sort -Vu | tail -n 1)"
    [ -n "$max_glibc" ] || fail "$bin has no GLIBC symbol versions"
    say "$bin: max GLIBC_$max_glibc"
    ver_le "$max_glibc" "$BASELINE" || \
      fail "$bin needs GLIBC_$max_glibc, above the $BASELINE baseline"
  done

  # The container runs as root for apt; hand the output back to the host user.
  # The install itself is tested as uid 1000 in a fresh container below.
  if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
    chown -R "$HOST_UID:$HOST_GID" "$TARGET_ROOT"
  fi

  say ""
  say "package: $PACKAGE"
  ls -l "$PACKAGE" "$PACKAGE/bin"
  say "tarball: $TARBALL"
  sha256sum "$TARBALL"
  stat -c 'size: %s bytes' "$TARBALL"
  exit 0
fi

# ---------------------------------------------------------------------------
# Host side: drive the Ubuntu 22.04 container.
# ---------------------------------------------------------------------------
[ "$(uname -m)" = "x86_64" ] || fail "the friend package is Linux x86_64 only"
command -v docker >/dev/null 2>&1 || fail "docker is required for the Ubuntu 22.04 build"

mkdir -p "$TARGET_ROOT"

say "building the friend package inside $IMAGE"
say "target: $TARGET_ROOT"
say "toolchain: $RUST_VERSION"

docker_run_args=(
  --rm
  -v "$ROOT:/work"
  -w /work
  -e OVVC_IN_GLIBC_CONTAINER=1
  -e OVVC_GLIBC_TARGET_DIR=/work/target/friend-glibc235
  -e OVVC_RUST_VERSION="$RUST_VERSION"
  -e CARGO_TERM_COLOR=never
)

# The container is root only for apt and rustup; the build output is chowned
# back to the host user at the end.
if [ "$(id -u)" -ne 0 ]; then
  docker_run_args+=(
    -e HOST_UID="$(id -u)"
    -e HOST_GID="$(id -g)"
  )
fi

docker run "${docker_run_args[@]}" "$IMAGE" \
  bash /work/scripts/package-friend-glibc235.sh

PACKAGE_ROOT="$TARGET_ROOT/friend-package"
PACKAGE="$PACKAGE_ROOT/ovvc-friend-linux-x86_64"
TARBALL="$PACKAGE_ROOT/ovvc-friend-linux-x86_64.tar.gz"
[ -f "$TARBALL" ] || fail "the build did not produce $TARBALL"

say ""
say "== fresh Ubuntu 22.04 container test =="
docker run --rm --user 1000:1000 -v "$PACKAGE:/pkg:ro" "$IMAGE" bash -c '
  set -euo pipefail
  echo "distro: $(. /etc/os-release; echo "$PRETTY_NAME")"
  echo "glibc:  $(ldd --version | head -n 1)"
  cd /pkg
  echo "bin/ovvc --version:"
  ./bin/ovvc --version
  test_home="$(mktemp -d)"
  echo "installer:"
  HOME="$test_home" bash /pkg/install.sh
  test -x "$test_home/.local/bin/ovvc-friend" || {
    echo "error: installer did not create ~/.local/bin/ovvc-friend" >&2
    exit 1
  }
  echo "installed CLI:"
  "$test_home/.local/opt/ovvc-friend/bin/ovvc" --version
  echo "launcher:"
  grep . "$test_home/.local/bin/ovvc-friend"
  rm -rf "$test_home"
'

say ""
say "tarball: $TARBALL"
stat -c 'size: %s bytes' "$TARBALL"
sha256sum "$TARBALL"
