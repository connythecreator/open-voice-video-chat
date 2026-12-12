#!/usr/bin/env bash
# Build the GUI for a dynamically linked musl target.
#
# A static musl GUI cannot open a window: winit, wayland and wgpu load X11,
# Wayland, xkbcommon and Vulkan with dlopen, and a static musl binary has no
# dynamic loader, so dlopen fails with "Dynamic loading not supported".
#
# This build is dynamic musl and must run on a musl userland such as Alpine,
# with the desktop libraries and a Vulkan driver installed there. A glibc
# desktop cannot run it, because the libraries it loads are glibc-linked.
#
# Alpine is the supported build and run environment:
#   apk add bash build-base pkgconf \
#     x11-libs/libX11-dev x11-libs/libXcursor-dev x11-libs/libXi-dev \
#     x11-libs/libXrandr-dev x11-libs/libxkbcommon-dev \
#     wayland-dev mesa-dev vulkan-loader-dev
#   scripts/build-musl-gui.sh
#
# A glibc desktop can build the normal GUI with:
#   cargo build --release -p ovvc-gui
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

target="${OVVC_MUSL_TARGET:-x86_64-unknown-linux-musl}"
linker="${MUSL_CC:-}"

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
    echo "error: no musl C compiler found" >&2
    echo "  Alpine:           apk add build-base pkgconf" >&2
    echo "  Debian or Ubuntu: sudo apt-get install musl-tools pkg-config" >&2
    echo "  Arch:             sudo pacman -S musl pkgconf" >&2
    echo "  or set MUSL_CC to a compiler that targets musl" >&2
    exit 1
fi

if ! command -v pkg-config >/dev/null 2>&1; then
    echo "error: pkg-config not found; the GUI window libraries need it" >&2
    echo "  Alpine: apk add pkgconf" >&2
    echo "  Debian or Ubuntu: sudo apt-get install pkg-config" >&2
    exit 1
fi

if ! cc -dumpmachine 2>/dev/null | grep -q musl; then
    echo "warning: this host is not musl, so the musl GUI will not run here" >&2
    echo "  build the glibc GUI with: cargo build --release -p ovvc-gui" >&2
fi

if ! { command -v rustup >/dev/null 2>&1 &&
       rustup target list --installed 2>/dev/null | grep -qx "$target"; } &&
   ! test -d "$(rustc --print sysroot)/lib/rustlib/$target"; then
    echo "error: Rust target $target is not installed" >&2
    echo "  install it with:" >&2
    echo "    rustup target add $target" >&2
    exit 1
fi

target_env="${target^^}"
target_env="${target_env//-/_}"
target_cc="CC_${target//-/_}"

export CC="$linker"
export "$target_cc=$linker"
# The GUI must stay dynamic so its libraries can be dlopen'd, so the musl
# linker is used explicitly here.
export "CARGO_TARGET_${target_env}_LINKER=$linker"
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=-crt-static"

out_dir="${OVVC_MUSL_OUT_DIR:-$ROOT/dist/musl-gui/$target}"
build_dir="${CARGO_TARGET_DIR:-$ROOT/target}/$target/release"

echo "building ovvc-gui for $target with $linker" >&2
cargo build --locked --release --target "$target" -p ovvc-gui "$@"

mkdir -p "$out_dir"
install -m 0755 "$build_dir/ovvc-gui" "$out_dir/ovvc-gui"

echo "wrote ovvc-gui to $out_dir" >&2
echo "run it on a musl userland with X11 or Wayland, libxkbcommon and a Vulkan driver" >&2
if command -v file >/dev/null 2>&1; then
    file "$out_dir/ovvc-gui" >&2
fi
