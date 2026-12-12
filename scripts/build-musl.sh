#!/usr/bin/env bash
# Build the headless ovvc binaries for a static musl target.
#
# Built: one multi-call ovvc (CLI, daemon and TUI in one binary, with the
# historical entry-point symlinks) plus ovvc-server. The GUI is deliberately
# not part of this build: the eframe/winit/wgpu stack loads X11,
# Wayland, xkbcommon and Vulkan with dlopen, and a static musl binary has no
# dynamic loader, so a static GUI fails at startup with "Dynamic loading not
# supported". Use scripts/build-musl-gui.sh for a dynamic musl GUI on a musl
# userland such as Alpine.
#
# The target is checked, never assumed. If the Rust target or the musl C
# compiler is missing this script stops with the command to install it.
#
# The C compiler is only needed for C dependencies (ring); the Rust link uses
# the default cc driver with the bundled musl crt and libc.a, which produces a
# static-pie binary. Debian's musl-gcc spec can turn that same link dynamic, so
# it is not used as the Rust linker.
#
# Usage:
#   scripts/build-musl.sh
#   OVVC_MUSL_TARGET=aarch64-unknown-linux-musl scripts/build-musl.sh
#   MUSL_CC=x86_64-linux-musl-gcc scripts/build-musl.sh
#   OVVC_MUSL_OUT_DIR=/tmp/ovvc-musl scripts/build-musl.sh
#
# CARGO_TARGET_DIR is respected; the default output directory is
# dist/musl/<target> under the repository root.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

target="${OVVC_MUSL_TARGET:-x86_64-unknown-linux-musl}"
linker="${MUSL_CC:-}"

# 1. Rust target. rustup's installed list is authoritative when rustup is
# present; the sysroot check still catches a target installed outside rustup.
target_installed() {
    if command -v rustup >/dev/null 2>&1; then
        rustup target list --installed 2>/dev/null | grep -qx "$target" && return 0
    fi
    test -d "$(rustc --print sysroot)/lib/rustlib/$target"
}

if ! target_installed; then
    echo "error: Rust target $target is not installed" >&2
    echo "  install it with:" >&2
    echo "    rustup target add $target" >&2
    exit 1
fi

# 2. musl C compiler. ring has C sources and needs a compiler that targets
# musl. A host glibc gcc is not enough.
if [ -z "$linker" ]; then
    for candidate in musl-gcc "${target%%-*}-linux-musl-gcc"; do
        if command -v "$candidate" >/dev/null 2>&1; then
            linker="$candidate"
            break
        fi
    done
fi
if [ -z "$linker" ] && cc -dumpmachine 2>/dev/null | grep -q musl; then
    linker=cc
fi

if [ -z "$linker" ] || ! command -v "$linker" >/dev/null 2>&1; then
    if [ -n "${MUSL_CC:-}" ]; then
        echo "error: MUSL_CC=$MUSL_CC is not executable or not on PATH" >&2
        exit 1
    fi
    echo "error: no musl C compiler found (needed by ring)" >&2
    echo "  Debian or Ubuntu: sudo apt-get install musl-tools" >&2
    echo "  Alpine:           apk add build-base" >&2
    echo "  Arch:             sudo pacman -S musl" >&2
    echo "  or set MUSL_CC to a compiler that targets musl" >&2
    exit 1
fi

target_cc="CC_${target//-/_}"

export CC="$linker"
export "$target_cc=$linker"
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static"

out_dir="${OVVC_MUSL_OUT_DIR:-$ROOT/dist/musl/$target}"
build_dir="${CARGO_TARGET_DIR:-$ROOT/target}/$target/release"
bins=(ovvc ovvc-server)

echo "building ${bins[*]} for $target with $linker" >&2
cargo build --locked --release --target "$target" \
    -p ovvc --no-default-features --features cli,daemon,tui,irc,notify,tray \
    -p ovvc-server "$@"

mkdir -p "$out_dir"
for bin in "${bins[@]}"; do
    install -m 0755 "$build_dir/$bin" "$out_dir/$bin"
done
# The historical names are symlinks; the binary reads argv[0], so an existing
# script or unit that execs ovvc-daemon or ovvc-tui keeps working.
for name in ovvc-daemon ovvc-tui ovvc-irc ovvc-cli; do
    ln -sf ovvc "$out_dir/$name"
done

echo "wrote ${bins[*]} to $out_dir (plus entry-point symlinks)" >&2
if command -v file >/dev/null 2>&1; then
    file "$out_dir"/* >&2
fi
