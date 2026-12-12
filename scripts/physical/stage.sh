#!/usr/bin/env bash
#
# Stage the physical two-machine harness onto the laptop.
#
# Builds the x86_64 `ovvc-daemon` and `ovvc-cli` release binaries and the IPC
# stats probe, kills any old harness daemon on the laptop, and replaces the
# staged copies under ~/ovvc-lan/. It deliberately does not build the unified
# `ovvc`/GUI binary: the window crate is under active work, and the daemon and
# CLI are independent of it.
#
# Usage:
#   scripts/physical/stage.sh                 # build and stage
#   scripts/physical/stage.sh --no-build      # only copy the existing binaries
#
# Environment:
#   LAPTOP_HOST  ssh destination   (default conleth@192.168.1.126)
#   SSH_KEY      private key       (default ~/.ssh/id_crimson_veil)
#   REMOTE_DIR   staging directory (default ~/ovvc-lan)
#
# The laptop needs no Rust toolchain. It does need the same CPU architecture:
# this harness proves the x86_64 PC <-> x86_64 laptop path. A Pi needs an
# aarch64 build and is not staged here.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
LAPTOP_HOST="${LAPTOP_HOST:-conleth@192.168.1.126}"
SSH_KEY="${SSH_KEY:-$HOME/.ssh/id_crimson_veil}"
REMOTE_DIR="${REMOTE_DIR:-~/ovvc-lan}"
BUILD=1
[[ "${1:-}" == "--no-build" ]] && BUILD=0

SSH=(ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15)
SCP=(scp -q -o BatchMode=yes -o ConnectTimeout=10)
if [[ -n "$SSH_KEY" ]]; then
    SSH+=(-i "$SSH_KEY")
    SCP+=(-i "$SSH_KEY")
fi

fail() {
    echo "stage: $*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || fail "missing required command: $1"
}

need cargo
need ssh
need scp

local_arch="$(uname -m)"
[[ "$local_arch" == "x86_64" ]] || fail "this staging path is x86_64 only, not $local_arch"

remote_arch="$("${SSH[@]}" "$LAPTOP_HOST" 'uname -m')" \
    || fail "cannot reach $LAPTOP_HOST over ssh"
[[ "$remote_arch" == "x86_64" ]] || fail "laptop is $remote_arch; this staging path is x86_64 only"

REMOTE_DIR_ABS=$("${SSH[@]}" "$LAPTOP_HOST" \
    "d=$REMOTE_DIR; mkdir -p \"\$d\" && cd \"\$d\" && pwd -P") \
    || fail "cannot create $REMOTE_DIR on the laptop"

if (( BUILD )); then
    echo "== building target/release/ovvc-daemon and ovvc-cli =="
    ( cd "$ROOT" && cargo build --release -p ovvc-daemon -p ovvc-cli )
    echo "== building the physical probe =="
    ( cd "$ROOT" && cargo build --release \
        --manifest-path scripts/physical/probe/Cargo.toml \
        --target-dir "$ROOT/target" )
fi

DAEMON="$ROOT/target/release/ovvc-daemon"
CLI="$ROOT/target/release/ovvc-cli"
PROBE="$ROOT/target/release/ovvc-physical-probe"
[[ -x "$DAEMON" ]] || fail "missing $DAEMON"
[[ -x "$CLI" ]] || fail "missing $CLI"
[[ -x "$PROBE" ]] || fail "missing $PROBE"

echo "== stopping old harness daemons on $LAPTOP_HOST =="
"${SSH[@]}" "$LAPTOP_HOST" "bash -s -- '$REMOTE_DIR_ABS'" <<'REMOTE'
dir=$1
for p in $(pgrep -x ovvc 2>/dev/null; pgrep -x ovvc-daemon 2>/dev/null); do
    cmd=$(tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null || true)
    case "$cmd" in
        *"$dir"*) kill "$p" 2>/dev/null || true ;;
    esac
done
sleep 0.4
mkdir -p "$dir"
REMOTE

echo "== copying to $LAPTOP_HOST:$REMOTE_DIR_ABS =="
"${SCP[@]}" "$DAEMON" "$LAPTOP_HOST:$REMOTE_DIR_ABS/ovvc-daemon.new"
"${SCP[@]}" "$CLI" "$LAPTOP_HOST:$REMOTE_DIR_ABS/ovvc-cli.new"
"${SCP[@]}" "$PROBE" "$LAPTOP_HOST:$REMOTE_DIR_ABS/ovvc-physical-probe.new"
"${SSH[@]}" "$LAPTOP_HOST" "bash -s -- '$REMOTE_DIR_ABS'" <<'REMOTE'
set -e
dir=$1
chmod 755 "$dir/ovvc-daemon.new" "$dir/ovvc-cli.new" "$dir/ovvc-physical-probe.new"
mv -f "$dir/ovvc-daemon.new" "$dir/ovvc-daemon"
mv -f "$dir/ovvc-cli.new" "$dir/ovvc-cli"
mv -f "$dir/ovvc-physical-probe.new" "$dir/ovvc-physical-probe"
"$dir/ovvc-cli" --version
REMOTE

echo "stage: ok"
