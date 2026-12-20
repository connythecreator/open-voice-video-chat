#!/usr/bin/env bash
# Launch two isolated GUI clients on the custom sealed UDP media path, so one
# person can exercise a complete call by hand.
#
#   scripts/manual-udp-call.sh
#   OVVC_STUN_SERVERS="stun.l.google.com:19302,stun1.l.google.com:19302" \
#       scripts/manual-udp-call.sh
#
# Build the GUI first: cargo build --release -p ovvc-gui
set -euo pipefail
export OVVC_NET_ALLOW_LOCAL=1

ROOT=$(cd "$(dirname "$0")/.." && pwd)
if [ -z "${OVVC_GUI:-}" ]; then
    if [ -x "$ROOT/target/release/ovvc-gui" ]; then
        GUI=$ROOT/target/release/ovvc-gui
    elif [ -x "$ROOT/target/debug/ovvc-gui" ]; then
        GUI=$ROOT/target/debug/ovvc-gui
    else
        echo "build first: cargo build --release -p ovvc-gui" >&2
        exit 1
    fi
else
    GUI=$OVVC_GUI
fi

BASE=${OVVC_MANUAL_DIR:-$ROOT/target/manual-udp-call}
mkdir -p "$BASE"

# The candidate the media socket publishes is its host address unless STUN is
# configured. Two endpoints are needed for classification, so pass a pair.
stun=""
if [ -n "${OVVC_STUN_SERVERS:-}" ]; then
    IFS=',' read -r -a servers <<< "$OVVC_STUN_SERVERS"
    quoted=""
    for server in "${servers[@]}"; do
        quoted="$quoted\"${server}\","
    done
    quoted=${quoted%,}
    stun="stun_servers = [$quoted]"
fi

for side in a b; do
    dir=$BASE/$side
    rm -rf "$dir"
    mkdir -p "$dir/data"
    cat > "$dir/config.toml" <<EOF
# Manual UDP call, client $side.
[daemon]
online = true

[daemon.network]
$stun

[media]
transport = "udp"

[audio]
backend = "auto"
EOF
done

pids=()
cleanup() {
    for pid in "${pids[@]}"; do
        kill "$pid" 2>/dev/null || true
    done
}
trap cleanup EXIT INT TERM

"$GUI" --config "$BASE/a/config.toml" --data-dir "$BASE/a/data" \
    --socket "$BASE/a/daemon.sock" &
pids+=($!)
sleep 1
"$GUI" --config "$BASE/b/config.toml" --data-dir "$BASE/b/data" \
    --socket "$BASE/b/daemon.sock" &
pids+=($!)

cat <<EOF
Two clients are running on the custom UDP media path.

  A data: $BASE/a
  B data: $BASE/b
  media:  transport = "udp"
  stun:   ${OVVC_STUN_SERVERS:-none (LAN or same-machine only)}

1. In window A, start a commune.
2. Open the invite action and copy the code.
3. In window B, join with that code.
4. Join the same voice channel in both windows.
5. Speak. In the VOICE panel the link line should read "link: udp ...".
   In expert mode the connection block shows the measured NAT profile.

Headphones are recommended: both clients capture and play on this machine.
Stop both windows or press Ctrl-C here.
EOF

wait
