#!/usr/bin/env bash
#
# Real two-machine voice test. Machine A runs here with the null audio
# backend and a synthetic 440 Hz tone, so the call carries a known signal.
# Machine B is reached over SSH and plays the call on its real speakers, so a
# person at B can hear it.
#
# Usage:
#   scripts/e2e-two-machines-voice.sh --stage
#
# Environment:
#   B_HOST   ssh destination, required
#   A_IP     A's LAN address, required (for example 192.168.1.5)
#   PORT     A's listen port, default 41000
#   HOLD_SECS how long to keep the call up, default 20
#   OVVC_BIN local release binary, default target/release/ovvc-cli
#   B_BIN    remote binary path, default ~/ovvc-lan/ovvc
#
# `--stage` copies the local release binaries to B first. B needs no Rust
# toolchain.
#
# The commune is created through a short-lived daemon, then the daemon is
# restarted with --online so it loads the commune and binds the configured
# listen address. Every CLI command names the socket, so the CLI never
# auto-spawns a daemon that would hold the store or the SSH channel.

set -euo pipefail
export OVVC_NET_ALLOW_LOCAL=1

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${OVVC_BIN:-$ROOT/target/release/ovvc-cli}"
DAEMON="$(dirname "$BIN")/ovvc-daemon"
B_HOST="${B_HOST:?set B_HOST to the ssh destination for machine B}"
B_BIN="${B_BIN:-~/ovvc-lan/ovvc}"
B_DAEMON="$(dirname "$B_BIN")/ovvc-daemon"
A_IP="${A_IP:?set A_IP to the LAN address of machine A}"
PORT="${PORT:-41000}"
HOLD_SECS="${HOLD_SECS:-20}"
GUILD="${GUILD:-voice-e2e}"
CHANNEL="${CHANNEL:-standup}"
B_INPUT="${B_INPUT:-default}"
B_OUTPUT="${B_OUTPUT:-}"

STAGE=0
[[ "${1:-}" == "--stage" ]] && STAGE=1

WORK="$(mktemp -d "${TMPDIR:-/tmp}/ovvc-voice.XXXXXX")"
A_DIR="$WORK/a"
B_DIR="/tmp/ovvc-voice-b"
A_SOCK="$A_DIR/daemon.sock"
B_SOCK="$B_DIR/daemon.sock"
A_CONFIG="$WORK/a.toml"
B_CONFIG="$WORK/b.toml"
A_LOG="$WORK/a-daemon.log"
B_LOG="$B_DIR/daemon.log"
A_PID=""

ssh_b() { ssh -n -o BatchMode=yes -o ConnectTimeout=10 "$B_HOST" "$@"; }

kill_a_test_daemon() {
    for p in $(pgrep -x ovvc-daemon 2>/dev/null); do
        if tr "\0" " " </proc/$p/cmdline 2>/dev/null | grep -q -- "--data-dir $A_DIR"; then
            kill $p 2>/dev/null
        fi
    done
}

kill_b_test_daemon() {
    ssh_b 'for p in $(pgrep -x ovvc-daemon 2>/dev/null); do
        if tr "\0" " " </proc/$p/cmdline 2>/dev/null | grep -q "ovvc-lan/ovvc-daemon"; then
            kill $p 2>/dev/null
        fi
    done' >/dev/null 2>&1 || true
}

cleanup() {
    set +e
    if [[ -n "$A_PID" ]]; then
        kill "$A_PID" 2>/dev/null
        wait "$A_PID" 2>/dev/null
    fi
    kill_a_test_daemon
    kill_b_test_daemon
    rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    [[ -f "$A_LOG" ]] && { echo "--- A ---" >&2; tail -50 "$A_LOG" >&2; }
    ssh_b "tail -50 $B_LOG 2>/dev/null" >&2 || true
    exit 1
}

wait_for() {
    local what=$1
    shift
    local deadline=$((SECONDS + 40))
    while (( SECONDS < deadline )); do
        if "$@" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.25
    done
    fail "timed out waiting for $what"
}

start_a() {
    : > "$A_LOG"
    "$DAEMON" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" "$@" \
        >"$A_LOG" 2>&1 &
    A_PID=$!
    wait_for "A daemon socket" test -S "$A_SOCK"
}

stop_a() {
    if [[ -n "$A_PID" ]]; then
        kill "$A_PID" 2>/dev/null
        wait "$A_PID" 2>/dev/null
        A_PID=""
    fi
    rm -f "$A_SOCK"
}

start_b() {
    ssh_b "nohup $B_DAEMON --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml $* \
        </dev/null >$B_LOG 2>&1 & echo \$! > $B_DIR/daemon.pid"
    wait_for "B daemon socket" ssh_b "test -S $B_SOCK"
}

stop_b() {
    ssh_b "if [ -f $B_DIR/daemon.pid ]; then kill \$(cat $B_DIR/daemon.pid) 2>/dev/null; rm -f $B_DIR/daemon.pid; fi" >/dev/null 2>&1 || true
    sleep 0.5
    rm -f "$B_SOCK" 2>/dev/null || true
    ssh_b "rm -f $B_SOCK" >/dev/null 2>&1 || true
}

[[ -x "$BIN" ]] || fail "missing $BIN (cargo build --release -p ovvc-cli -p ovvc-daemon)"
[[ -x "$DAEMON" ]] || fail "missing $DAEMON"

kill_b_test_daemon

if (( STAGE )); then
    echo "== staging binaries to $B_HOST =="
    ssh_b "mkdir -p \$(dirname $B_BIN) $B_DIR"
    scp -q -o BatchMode=yes -o ConnectTimeout=10 "$BIN" "$B_HOST:$B_BIN"
    scp -q -o BatchMode=yes -o ConnectTimeout=10 "$DAEMON" "$B_HOST:$B_DAEMON"
    ssh_b "chmod +x $B_BIN $B_DAEMON"
fi

cat > "$A_CONFIG" <<EOF
[audio]
backend = "null"

[daemon]
tray = false

[daemon.network]
listen = ["/ip4/$A_IP/tcp/$PORT"]
EOF

cat > "$B_CONFIG" <<'EOF'
[audio]
backend = "alsa"

[daemon]
tray = false
EOF

echo "== preparing identities =="
rm -rf "$A_DIR"
"$BIN" --data-dir "$A_DIR" init >/dev/null
PEER=$("$BIN" --data-dir "$A_DIR" id | sed -n 's/^peer: //p')
[[ -n "$PEER" ]] || fail "no peer id from A"
# `id` starts a short-lived daemon; it must release the store before ours starts.
kill_a_test_daemon
sleep 0.5
ssh_b "rm -rf $B_DIR && mkdir -p $B_DIR"
scp -q -o BatchMode=yes "$B_CONFIG" "$B_HOST:$B_DIR/config.toml"
ssh_b "$B_BIN --data-dir $B_DIR --config $B_DIR/config.toml init </dev/null >/dev/null 2>&1"
kill_b_test_daemon
sleep 0.5

echo "== creating the commune through a short-lived A daemon =="
start_a
"$BIN" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" \
    guild create "$GUILD" >/dev/null
"$BIN" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" \
    channel create "$GUILD" "$CHANNEL" --voice >/dev/null
stop_a

echo "== starting A online (null backend, 440 Hz tone, listen $A_IP:$PORT) =="
start_a --online --audio-test-tone-hz 440
wait_for "A listening port" bash -c "ss -ltn 2>/dev/null | grep -q ':$PORT '"

echo "== A creates the invite =="
INVITE=$("$BIN" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" \
    guild invite "$GUILD" --peer "/ip4/$A_IP/tcp/$PORT/p2p/$PEER")
[[ -n "$INVITE" ]] || fail "empty invite"

echo "== B joins through a short-lived daemon =="
start_b
ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
    guild join '$INVITE' </dev/null >/dev/null 2>&1"
stop_b

echo "== starting B online (alsa, real speakers) =="
start_b --online

if [[ -n "$B_OUTPUT" ]]; then
    echo "== choosing B devices through the picker =="
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        audio set --input '$B_INPUT' --output '$B_OUTPUT'" 2>&1 | sed 's/^/  /'
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        audio devices" 2>&1 | grep '^\*' | sed 's/^/  current /'
fi

echo "== both join the voice channel =="
"$BIN" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" \
    voice "$GUILD" join "$CHANNEL" >/dev/null
ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
    voice '$GUILD' join '$CHANNEL' </dev/null >/dev/null 2>&1"

echo "== waiting for B's real backend to report playback =="
deadline=$((SECONDS + 40))
STATUS=""
while (( SECONDS < deadline )); do
    STATUS=$(ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        voice '$GUILD' status '$CHANNEL'" 2>&1 || true)
    if printf '%s' "$STATUS" | grep -q 'backend=alsa'; then
        break
    fi
    sleep 1
done
printf '%s\n' "$STATUS"

if [[ "${LIVE_SWITCH:-0}" == 1 && -n "$B_OUTPUT" ]]; then
    echo "== live switch on B: $B_OUTPUT -> default -> $B_OUTPUT =="
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        audio set --input '$B_INPUT' --output default" >/dev/null 2>&1
    sleep 3
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        voice '$GUILD' status '$CHANNEL'" 2>&1 | grep '^audio:' | sed 's/^/  after default: /'
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        audio set --input '$B_INPUT' --output '$B_OUTPUT'" >/dev/null 2>&1
    sleep 3
    ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml \
        voice '$GUILD' status '$CHANNEL'" 2>&1 | grep '^audio:' | sed 's/^/  after picked: /'
fi

echo
echo "== the 440 Hz tone should now be audible on B's speakers for ${HOLD_SECS}s =="
sleep "$HOLD_SECS"

echo
echo "== B status =="
ssh_b "$B_BIN --data-dir $B_DIR --socket $B_SOCK --config $B_DIR/config.toml voice '$GUILD' status '$CHANNEL'" 2>&1 || true
echo "== A status =="
"$BIN" --data-dir "$A_DIR" --socket "$A_SOCK" --config "$A_CONFIG" voice "$GUILD" status "$CHANNEL" 2>&1 || true
