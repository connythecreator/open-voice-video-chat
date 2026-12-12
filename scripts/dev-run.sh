#!/usr/bin/env bash
#
# Manual dev runner. Drives real binaries from a release build.
#
#   scripts/dev-run.sh build             # cargo build --release (manual target dir)
#   scripts/dev-run.sh solo [--no-gui]   # daemon + GUI, fresh profile
#   scripts/dev-run.sh pair              # A and B joined, both keep a live node
#   scripts/dev-run.sh status
#   scripts/dev-run.sh stop
#   scripts/dev-run.sh reset             # stop and delete .dev-run
#
# pair mode leaves two FIFOs so you can type into either side:
#   echo 'hello from A' > /tmp/ovvc-dev/pair/a.stdin
#   echo 'hello from B' > /tmp/ovvc-dev/pair/b.stdin
# and read their output with: tail -f /tmp/ovvc-dev/pair/a.log
#
# State lives under /tmp/ovvc-dev (override with OVVC_DEV_RUN); the path must
# stay short because a Unix socket path cannot exceed SUN_LEN. OVVC_NET_ALLOW_LOCAL=1 is set
# because loopback dialing is refused by default.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BASE="${OVVC_DEV_BUILD:-/home/conleth/.cache/ovvc-manual-target/release}"
CLI="$BASE/ovvc"
DAEMON="$BASE/ovvc-daemon"
GUI="$BASE/ovvc-gui"
TUI="$BASE/ovvc-tui"
RUN="${OVVC_DEV_RUN:-/tmp/ovvc-dev}"
export OVVC_NET_ALLOW_LOCAL=1

die() { echo "error: $*" >&2; exit 1; }
need() { [[ -x "$1" ]] || die "missing $1 (run: scripts/dev-run.sh build)"; }

wait_for() { # file pattern tries
    local file="$1" pattern="$2" tries="${3:-120}"
    for _ in $(seq 1 "$tries"); do
        grep -q "$pattern" "$file" 2>/dev/null && return 0
        sleep 0.25
    done
    return 1
}

wait_socket() {
    local sock="$1" tries="${2:-120}"
    for _ in $(seq 1 "$tries"); do
        [[ -S "$sock" ]] && return 0
        sleep 0.25
    done
    return 1
}

stop_all() {
    [[ -d "$RUN" ]] || return 0
    for f in "$RUN"/*.pid; do
        [[ -f "$f" ]] || continue
        kill "$(cat "$f")" 2>/dev/null || true
        rm -f "$f"
    done
    pkill -f "$BASE/ovvc" 2>/dev/null || true
    echo stopped
}

cmd_solo() {
    need "$CLI"; need "$DAEMON"
    local gui=1
    [[ "${1:-}" == "--no-gui" ]] && gui=0
    stop_all >/dev/null 2>&1 || true
    local dir="$RUN/solo" data="$RUN/solo/data" sock="$RUN/solo/daemon.sock"
    rm -rf "$dir"; mkdir -p "$dir"

    "$DAEMON" --data-dir "$data" --socket "$sock" >"$dir/daemon.log" 2>&1 &
    echo $! >"$dir/solo.pid"
    wait_socket "$sock" || { tail -20 "$dir/daemon.log" >&2; die "daemon socket missing"; }

    "$CLI" --data-dir "$data" --socket "$sock" guild create demo >/dev/null
    "$CLI" --data-dir "$data" --socket "$sock" send demo general "hello from the dev build" >/dev/null

    echo
    echo "daemon: $sock"
    echo "data:   $data"
    echo "guild:  demo"
    echo
    echo "CLI:"
    echo "  $CLI --data-dir $data --socket $sock history demo general"
    echo "  $CLI --data-dir $data --socket $sock send demo general 'another one'"
    echo "  $CLI --data-dir $data --socket $sock doctor"
    echo
    if [[ "$gui" == 1 ]]; then
        need "$GUI"
        echo "opening GUI; close it to return"
        OVVC_DATA_DIR="$data" OVVC_SOCKET="$sock" "$GUI"
    else
        echo "frontends:"
        echo "  OVVC_DATA_DIR=$data OVVC_SOCKET=$sock $GUI"
        echo "  OVVC_DATA_DIR=$data OVVC_SOCKET=$sock $TUI"
    fi
}

cmd_pair() {
    need "$CLI"; need "$DAEMON"
    stop_all >/dev/null 2>&1 || true
    local dir="$RUN/pair" port="${OVVC_DEV_PORT:-43210}"
    rm -rf "$dir"; mkdir -p "$dir/a" "$dir/b"
    local a_data="$dir/a/data" b_data="$dir/b/data"
    local a_sock="$dir/a/daemon.sock" b_sock="$dir/b/daemon.sock"

    # A: daemon, guild, and a live chat process that listens on the LAN-ish loopback.
    "$DAEMON" --data-dir "$a_data" --socket "$a_sock" >"$dir/a/daemon.log" 2>&1 &
    echo $! >"$dir/a/daemon.pid"
    wait_socket "$a_sock" || die "A daemon socket missing"
    "$CLI" --data-dir "$a_data" --socket "$a_sock" guild create demo >/dev/null

    mkfifo "$dir/a.stdin"
    sleep infinity >"$dir/a.stdin" &
    echo $! >"$dir/a.stdin.pid"
    "$CLI" --data-dir "$a_data" --socket "$a_sock" chat demo \
        --listen "/ip4/127.0.0.2/tcp/$port" <"$dir/a.stdin" >"$dir/a/chat.log" 2>&1 &
    echo $! >"$dir/a/chat.pid"
    wait_for "$dir/a/chat.log" "listening: " || { tail -20 "$dir/a/chat.log" >&2; die "A chat did not listen"; }

    local peer code
    peer="$("$CLI" --data-dir "$a_data" --socket "$a_sock" id | sed -n 's/^peer: //p')"
    [[ -n "$peer" ]] || die "could not read A's peer id"
    code="$("$CLI" --data-dir "$a_data" --socket "$a_sock" guild invite demo \
        --peer "/ip4/127.0.0.2/tcp/$port/p2p/$peer" | tail -1)"
    [[ -n "$code" ]] || die "could not mint an invite"

    # B: daemon, join, then a live chat that dials A.
    "$DAEMON" --data-dir "$b_data" --socket "$b_sock" >"$dir/b/daemon.log" 2>&1 &
    echo $! >"$dir/b/daemon.pid"
    wait_socket "$b_sock" || die "B daemon socket missing"
    "$CLI" --data-dir "$b_data" --socket "$b_sock" guild join "$code" >/dev/null

    mkfifo "$dir/b.stdin"
    sleep infinity >"$dir/b.stdin" &
    echo $! >"$dir/b.stdin.pid"
    "$CLI" --data-dir "$b_data" --socket "$b_sock" chat demo \
        --dial "/ip4/127.0.0.2/tcp/$port/p2p/$peer" <"$dir/b.stdin" >"$dir/b/chat.log" 2>&1 &
    echo $! >"$dir/b/chat.pid"
    wait_for "$dir/b/chat.log" "synced with" || echo "warning: B has not logged a sync yet (check /tmp/ovvc-dev/pair/b/chat.log)"

    "$CLI" --data-dir "$a_data" --socket "$a_sock" send demo general "from A" >/dev/null
    sleep 1
    "$CLI" --data-dir "$b_data" --socket "$b_sock" send demo general "from B" >/dev/null
    sleep 1

    echo
    echo "A socket: $a_sock   chat log: $dir/a/chat.log"
    echo "B socket: $b_sock   chat log: $dir/b/chat.log"
    echo
    echo "Type into either side:"
    echo "  echo 'hello from A' > $dir/a.stdin"
    echo "  echo 'hello from B' > $dir/b.stdin"
    echo "  tail -f $dir/a/chat.log"
    echo
    echo "Both histories (should agree):"
    echo "  $CLI --data-dir $a_data --socket $a_sock history demo general"
    echo "  $CLI --data-dir $b_data --socket $b_sock history demo general"
    echo
    echo "Or attach a frontend:"
    echo "  OVVC_DATA_DIR=$a_data OVVC_SOCKET=$a_sock $GUI"
    echo "  OVVC_DATA_DIR=$b_data OVVC_SOCKET=$b_sock $GUI"
}

cmd_status() {
    [[ -d "$RUN" ]] || { echo "no .dev-run"; return 0; }
    local any=0
    for f in "$RUN"/*/*.pid "$RUN"/*.pid; do
        [[ -f "$f" ]] || continue
        local name pid; name="${f#"$RUN"/}"; name="${name%.pid}"; pid="$(cat "$f")"
        if kill -0 "$pid" 2>/dev/null; then echo "$name: running (pid $pid)"; else echo "$name: dead"; fi
        any=1
    done
    [[ $any == 1 ]] || echo "nothing recorded"
    echo "ovvc-daemon processes: $(pgrep -x ovvc-daemon 2>/dev/null | wc -l)"
}

case "${1:-}" in
    build)
        CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/home/conleth/.cache/ovvc-manual-target}" \
            cargo build --release -p ovvc
        # The manual runner still uses the five historical names. They are
        # symlinks to the multi-call binary, which reads argv[0].
        for name in ovvc-daemon ovvc-gui ovvc-tui ovvc-irc; do
            ln -sf ovvc "$BASE/$name"
        done ;;
    solo) shift; cmd_solo "${1:-}" ;;
    pair) cmd_pair ;;
    status) cmd_status ;;
    stop) stop_all ;;
    reset) stop_all; rm -rf "$RUN"; echo "removed $RUN" ;;
    *) sed -n '3,22p' "$0" | sed 's/^# \{0,1\}//' ;;
esac
