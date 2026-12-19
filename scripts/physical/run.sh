#!/usr/bin/env bash
#
# Physical two-machine voice harness: the founder PC and the laptop talk over
# the LAN, never over loopback. Phase 1 proves a sealed call with audio on both
# sides. Phase 2 restarts the PC daemon and captures whether the two sides
# converge again to one epoch with sealed playback and no stale control-frame
# errors.
#
# Prerequisites:
#   scripts/physical/stage.sh          # builds and copies ovvc + probe
#
# Usage:
#   scripts/physical/run.sh             # both phases
#   PHASE=1 scripts/physical/run.sh     # Phase 1 only
#   PHASE=2 scripts/physical/run.sh     # Phase 2 only (fresh call, then restart)
#
# Environment:
#   PC_IP        PC LAN address       (default 192.168.1.5)
#   PORT         PC listen port       (default 45231)
#   LAPTOP_HOST  ssh destination      (default conleth@192.168.1.126)
#   SSH_KEY      private key          (default ~/.ssh/id_crimson_veil)
#   REMOTE_DIR   staged binaries      (default ~/ovvc-lan)
#   GUILD        commune name         (default physical-voice)
#   CHANNEL      voice channel name   (default standup)
#   OUT_DIR      evidence directory   (default /tmp/opencode/physical/<run-id>)
#
# Exit codes: 0 both phases passed, 2 Phase 1 failed, 3 Phase 2 failed,
# 4 environment/staging failure.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
DAEMON_BIN="${OVVC_DAEMON:-$ROOT/target/release/ovvc-daemon}"
CLI_BIN="${OVVC_CLI:-$ROOT/target/release/ovvc-cli}"
PROBE="${OVVC_PROBE:-$ROOT/target/release/ovvc-physical-probe}"

PC_IP="${PC_IP:-192.168.1.5}"
PORT="${PORT:-45231}"
LAPTOP_IP="${LAPTOP_IP:-192.168.1.126}"
LAPTOP_PORT="${LAPTOP_PORT:-45232}"
LAPTOP_HOST="${LAPTOP_HOST:-conleth@192.168.1.126}"
SSH_KEY="${SSH_KEY:-$HOME/.ssh/id_crimson_veil}"
REMOTE_DIR="${REMOTE_DIR:-~/ovvc-lan}"
GUILD="${GUILD:-physical-voice}"
CHANNEL="${CHANNEL:-standup}"
PHASE="${PHASE:-all}"
WAIT_SECS="${WAIT_SECS:-90}"

RUN_ID="$(date +%Y%m%d-%H%M%S)-$$"
WORK="${WORK:-/tmp/opencode/physical/run-$RUN_ID}"
OUT_DIR="${OUT_DIR:-/tmp/opencode/physical/$RUN_ID}"
PC_DIR="$WORK/pc"
PC_SOCK="$PC_DIR/daemon.sock"
PC_CONFIG="$WORK/pc.toml"
LAPTOP_WORK="/tmp/ovvc-physical-$RUN_ID"
LAPTOP_DIR="$LAPTOP_WORK/laptop"
LAPTOP_SOCK="$LAPTOP_DIR/daemon.sock"
LAPTOP_LOG="$LAPTOP_DIR/daemon.log"

SSH=(ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15)
SCP=(scp -q -o BatchMode=yes -o ConnectTimeout=10)
if [[ -n "$SSH_KEY" ]]; then
    SSH+=(-i "$SSH_KEY")
    SCP+=(-i "$SSH_KEY")
fi

PC_PID=""
PC_TAG=""
RESULT=0
CURRENT_PHASE="setup"

mkdir -p "$WORK" "$OUT_DIR"
LOG="$OUT_DIR/evidence.txt"
: >"$LOG"

say() {
    printf '%s\n' "$*" | tee -a "$LOG"
}

ssh_l() {
    "${SSH[@]}" "$LAPTOP_HOST" "$@"
}

cli_pc() {
    timeout 45 "$CLI_BIN" --data-dir "$PC_DIR" --socket "$PC_SOCK" --config "$PC_CONFIG" "$@"
}

cli_l() {
    ssh_l "timeout 45 '$LAPTOP_CLI' --data-dir '$LAPTOP_DIR' --socket '$LAPTOP_SOCK' --config '$LAPTOP_DIR/config.toml' $*"
}

probe_pc() {
    "$PROBE" --socket "$PC_SOCK" --guild "$GUILD" --channel "$CHANNEL" --side pc "$@"
}

probe_l() {
    ssh_l "'$LAPTOP_PROBE' --socket '$LAPTOP_SOCK' --guild '$GUILD' --channel '$CHANNEL' --side laptop $*"
}

env_fail() {
    say "FAIL environment: $*"
    RESULT=4
    exit 4
}

phase_fail() {
    say "FAIL $CURRENT_PHASE: $*"
    RESULT=$2
    exit "$2"
}

field() {
    # field <file> <key>
    sed -n "s/^$2=//p" "$1" | head -n 1
}

kill_pid() {
    local pid=$1
    [[ -n "$pid" ]] || return 0
    kill "$pid" 2>/dev/null || true
    for _ in $(seq 1 50); do
        kill -0 "$pid" 2>/dev/null || return 0
        sleep 0.1
    done
    kill -9 "$pid" 2>/dev/null || true
}

stop_pc() {
    if [[ -n "$PC_PID" ]]; then
        kill_pid "$PC_PID"
        wait "$PC_PID" 2>/dev/null || true
        PC_PID=""
    fi
    # A CLI-spawned daemon or one left by an interrupted run names this dir.
    for p in $(pgrep -x ovvc 2>/dev/null; pgrep -x ovvc-daemon 2>/dev/null); do
        cmd=$(tr '\0' ' ' <"/proc/$p/cmdline" 2>/dev/null || true)
        case "$cmd" in
            *"$PC_DIR"*) kill "$p" 2>/dev/null || true ;;
        esac
    done
    rm -f "$PC_SOCK"
}

stop_laptop() {
    ssh_l "if [ -f '$LAPTOP_DIR/daemon.pid' ]; then kill \$(cat '$LAPTOP_DIR/daemon.pid') 2>/dev/null || true; fi" \
        >/dev/null 2>&1 || true
    ssh_l "for p in \$(pgrep -x ovvc 2>/dev/null; pgrep -x ovvc-daemon 2>/dev/null); do cmd=\$(tr '\\0' ' ' </proc/\$p/cmdline 2>/dev/null || true); case \"\$cmd\" in *'$LAPTOP_DIR'*) kill \$p 2>/dev/null || true ;; esac; done" \
        >/dev/null 2>&1 || true
}

collect_logs() {
    set +e
    [[ -f "$PC_DIR/daemon.log" ]] && cp "$PC_DIR/daemon.log" "$OUT_DIR/pc-daemon.log"
    [[ -f "$PC_DIR/daemon.log.1" ]] && cp "$PC_DIR/daemon.log.1" "$OUT_DIR/pc-daemon.log.1"
    ssh_l "cat '$LAPTOP_LOG' 2>/dev/null" >"$OUT_DIR/laptop-daemon.log" 2>/dev/null
    ssh_l "cat '$LAPTOP_LOG.1' 2>/dev/null" >"$OUT_DIR/laptop-daemon.log.1" 2>/dev/null
    for f in "$OUT_DIR"/pc-daemon-*.stderr.log; do
        [[ -f "$f" ]] || continue
    done
    ssh_l "cat '$LAPTOP_DIR/daemon-stderr.log' 2>/dev/null" \
        >"$OUT_DIR/laptop-daemon-stderr.log" 2>/dev/null
    for tag in setup phase1 phase2 phase2a; do
        ssh_l "cat '$LAPTOP_DIR/daemon-$tag.stderr.log' 2>/dev/null" \
            >"$OUT_DIR/laptop-daemon-$tag.stderr.log" 2>/dev/null
    done
    set -e
}

cleanup() {
    local status=$?
    set +e
    collect_logs
    stop_pc
    stop_laptop
    rm -rf "$PC_DIR"
    ssh_l "rm -rf '$LAPTOP_WORK'" >/dev/null 2>&1 || true
    say "evidence: $OUT_DIR"
    # Preserve the harness's intended exit code over the trap's last status.
    if (( RESULT != 0 )); then
        exit "$RESULT"
    fi
    exit "$status"
}
trap cleanup EXIT

wait_socket() {
    local what=$1 path=$2 deadline=$((SECONDS + 20))
    while (( SECONDS < deadline )); do
        [[ -S "$path" ]] && return 0
        sleep 0.1
    done
    phase_fail "timed out waiting for $what ($path)" 4
}

wait_remote_socket() {
    local what=$1 path=$2 deadline=$((SECONDS + 20))
    while (( SECONDS < deadline )); do
        ssh_l "test -S '$path'" >/dev/null 2>&1 && return 0
        sleep 0.2
    done
    phase_fail "timed out waiting for $what ($path)" 4
}

wait_port() {
    local deadline=$((SECONDS + 20))
    while (( SECONDS < deadline )); do
        ss -ltn 2>/dev/null | grep -q ":$PORT " && return 0
        sleep 0.2
    done
    phase_fail "PC daemon never listened on TCP $PORT" 4
}

start_pc() {
    # start_pc <tag> <online:0|1>
    local tag=$1 online=$2
    local extra=()
    (( online )) && extra=(--online)
    PC_TAG="$tag"
    : >"$OUT_DIR/pc-daemon-$tag.stderr.log"
    "$DAEMON_BIN" --data-dir "$PC_DIR" --socket "$PC_SOCK" --config "$PC_CONFIG" \
        "${extra[@]}" --audio-test-tone-hz 440 \
        >>"$OUT_DIR/pc-daemon-$tag.stderr.log" 2>&1 &
    PC_PID=$!
    wait_socket "PC daemon socket" "$PC_SOCK"
    if (( online )); then
        wait_port
    fi
    return 0
}

start_laptop() {
    local tag=$1
    ssh_l "set -e
        rm -f '$LAPTOP_SOCK'
        : >'$LAPTOP_DIR/daemon-$tag.stderr.log'
        nohup '$LAPTOP_DAEMON' --data-dir '$LAPTOP_DIR' --socket '$LAPTOP_SOCK' \
            --config '$LAPTOP_DIR/config.toml' --online --audio-test-tone-hz 440 \
            </dev/null >>'$LAPTOP_DIR/daemon-$tag.stderr.log' 2>&1 &
        echo \$! >'$LAPTOP_DIR/daemon.pid'"
    wait_remote_socket "laptop daemon socket" "$LAPTOP_SOCK"
}

stats_ok() {
    local file=$1
    [[ "$(field "$file" ok)" == "true" ]]
}

check_side() {
    # check_side <label> <file> <budget-file>
    local label=$1 file=$2 log=$3
    if ! stats_ok "$file"; then
        cat "$file" | tee -a "$LOG" >/dev/null
        say "  $label last sample:"
        sed 's/^/    /' "$file" | tee -a "$LOG"
        phase_fail "$label did not reach sealed playback" "$RESULT_PHASE"
    fi
    say "  $label sealed call: members=$(field "$file" members) transport=$(field "$file" transport) e2ee=$(field "$file" e2ee) key_confirmed=$(field "$file" key_confirmed) played=$(field "$file" played) rms=$(field "$file" rms) epoch=$(field "$file" epoch) e2ee_errors=$(field "$file" e2ee_errors)"
}

wait_phase_stats() {
    # wait_phase_stats <phase-number> <tag> <exit-code>
    local phase_num=$1 tag=$2 code=$3
    local pc_out="$OUT_DIR/phase${phase_num}-pc-stats.txt"
    local l_out="$OUT_DIR/phase${phase_num}-laptop-stats.txt"

    if ! probe_pc --wait "$WAIT_SECS" >"$pc_out" 2>"$OUT_DIR/phase${phase_num}-pc-probe.err"; then
        cat "$pc_out" >>"$LOG"
        say "  PC last sample:"
        sed 's/^/    /' "$pc_out" | tee -a "$LOG"
        phase_fail "PC call did not seal after ${WAIT_SECS}s" "$code"
    fi
    if ! probe_l --wait "$WAIT_SECS" >"$l_out" 2>"$OUT_DIR/phase${phase_num}-laptop-probe.err"; then
        cat "$l_out" >>"$LOG"
        say "  laptop last sample:"
        sed 's/^/    /' "$l_out" | tee -a "$LOG"
        phase_fail "laptop call did not seal after ${WAIT_SECS}s" "$code"
    fi

    check_side "PC" "$pc_out" ""
    check_side "laptop" "$l_out" ""

    local pc_epoch l_epoch
    pc_epoch=$(field "$pc_out" epoch)
    l_epoch=$(field "$l_out" epoch)
    if [[ "$pc_epoch" != "$l_epoch" ]]; then
        say "  epochs diverged: PC=$pc_epoch laptop=$l_epoch"
        phase_fail "the two sides settled on different media epochs" "$code"
    fi
    say "  matching epoch: $pc_epoch"
}

scan_window() {
    # scan_window <phase-number> <pc-log-offset> <laptop-log-offset>
    local phase_num=$1 pc_offset=$2 l_offset=$3
    local pc_window="$OUT_DIR/phase${phase_num}-pc-repair-window.log"
    local l_window="$OUT_DIR/phase${phase_num}-laptop-repair-window.log"
    # Raw failures only. The generic phrase "confirmation that did not match"
    # also appears inside the deliberate recovery line, so it is not a failure
    # pattern by itself.
    local hard="the peer's key confirmation did not match|the hybrid key ciphertext did not decapsulate|has no usable media key|media encryption failed|rejected control frame|outside the call"
    # Deliberate rotations are the repair, not the failure. Record them.
    local recovery="rotated the call key after (a confirmation that did not match|a ciphertext that did not decapsulate)"
    : >"$pc_window"
    : >"$l_window"

    if [[ -f "$PC_DIR/daemon.log" ]]; then
        tail -c +"$((pc_offset + 1))" "$PC_DIR/daemon.log" >>"$pc_window" 2>/dev/null || true
    fi
    cat "$OUT_DIR/pc-daemon-$PC_TAG.stderr.log" >>"$pc_window" 2>/dev/null || true

    ssh_l "tail -c +'$((l_offset + 1))' '$LAPTOP_LOG' 2>/dev/null" \
        >>"$l_window" 2>/dev/null || true
    ssh_l "cat '$LAPTOP_DIR/daemon-$PC_TAG.stderr.log' 2>/dev/null" \
        >>"$l_window" 2>/dev/null || true

    # Record deliberate key rotations as recovery, not failure.
    local recoveries
    recoveries=$(grep -E "$recovery" "$pc_window" "$l_window" 2>/dev/null || true)
    if [[ -n "$recoveries" ]]; then
        say "  recovery, not failure:"
        printf '%s\n' "$recoveries" | sed 's/^/    /' | tee -a "$LOG"
    fi

    # A stale frame the daemon deliberately repairs is logged as
    # "ignored stale voice control frame" and is not surfaced to a user. Keep
    # it in the repair-window evidence but out of the failure scan. A key
    # rotation line is likewise filtered before the raw-failure check.
    local filtered hits
    filtered=$(grep -v 'ignored stale voice control frame' "$pc_window" "$l_window" 2>/dev/null \
        | grep -vE "$recovery" 2>/dev/null || true)
    hits=$(printf '%s\n' "$filtered" | grep -E "$hard" 2>/dev/null || true)
    if [[ -n "$hits" ]]; then
        say "  hard-forbidden lines during the repair window:"
        printf '%s\n' "$hits" | sed 's/^/    /' | tee -a "$LOG"
        phase_fail "the daemon logged a hard-forbidden voice/media line during the repair window" 3
    fi
    say "  repair window clean: no rejected frame, outside-the-call error, unusable media key, raw confirmation failure or decapsulation failure"
    say "  (recovery rotations and ignored stale repair frames are evidence, not failures)"
}

echo "== physical two-machine voice harness =="
say "run: $RUN_ID"
say "PC: $PC_IP port $PORT ($(uname -m))"
say "laptop: $LAPTOP_HOST ($LAPTOP_IP port $LAPTOP_PORT)"
say "phases: $PHASE"

# --- environment -----------------------------------------------------------
[[ -x "$DAEMON_BIN" ]] || env_fail "missing $DAEMON_BIN; run scripts/physical/stage.sh"
[[ -x "$CLI_BIN" ]] || env_fail "missing $CLI_BIN; run scripts/physical/stage.sh"
[[ -x "$PROBE" ]] || env_fail "missing $PROBE; run scripts/physical/stage.sh"
command -v ssh >/dev/null || env_fail "ssh is not installed"
command -v scp >/dev/null || env_fail "scp is not installed"

REMOTE_DIR_ABS=$(ssh_l "cd $REMOTE_DIR && pwd -P") \
    || env_fail "cannot reach $LAPTOP_HOST or resolve $REMOTE_DIR"
LAPTOP_DAEMON="$REMOTE_DIR_ABS/ovvc-daemon"
LAPTOP_CLI="$REMOTE_DIR_ABS/ovvc-cli"
LAPTOP_PROBE="$REMOTE_DIR_ABS/ovvc-physical-probe"
ssh_l "test -x '$LAPTOP_DAEMON'" || env_fail "missing $LAPTOP_DAEMON; run scripts/physical/stage.sh"
ssh_l "test -x '$LAPTOP_CLI'" || env_fail "missing $LAPTOP_CLI; run scripts/physical/stage.sh"
ssh_l "test -x '$LAPTOP_PROBE'" || env_fail "missing $LAPTOP_PROBE; run scripts/physical/stage.sh"

if ss -ltn 2>/dev/null | grep -q ":$PORT "; then
    env_fail "PC port $PORT is already in use; pick another with PORT=<n>"
fi
if ssh_l "ss -ltn 2>/dev/null | grep -q ':$LAPTOP_PORT '"; then
    env_fail "laptop port $LAPTOP_PORT is already in use; pick another with LAPTOP_PORT=<n>"
fi

say ""
say "firewall check (PC):"
"$CLI_BIN" firewall check --port "$PORT" 2>&1 | sed 's/^/  /' | tee -a "$LOG"

# --- prepare identities and configuration -----------------------------------
ssh_l "rm -rf '$LAPTOP_WORK' && mkdir -p '$LAPTOP_DIR'" \
    || env_fail "cannot create $LAPTOP_DIR"
rm -rf "$PC_DIR"
mkdir -p "$PC_DIR"

cat >"$PC_CONFIG" <<EOF
[audio]
backend = "null"
sample_rate = 48000
frame_ms = 20
profile = "voice-standard"

[daemon]
tray = false

[daemon.network]
listen = ["/ip4/$PC_IP/tcp/$PORT"]

[media]
transport = "webrtc"
ice_servers = []
force_relay = false
allow_loopback_candidates = false
allow_lan_candidates = true
EOF

cat >"$OUT_DIR/laptop.toml" <<EOF
[audio]
backend = "null"
sample_rate = 48000
frame_ms = 20
profile = "voice-standard"

[daemon]
tray = false

[daemon.network]
listen = ["/ip4/$LAPTOP_IP/tcp/$LAPTOP_PORT"]

[media]
transport = "webrtc"
ice_servers = []
force_relay = false
allow_loopback_candidates = false
allow_lan_candidates = true
EOF
"${SCP[@]}" "$OUT_DIR/laptop.toml" "$LAPTOP_HOST:$LAPTOP_DIR/config.toml"

# The daemons create their own identities on first open. Do not run `init`
# here: the CLI's init attaches to a daemon, and on a fresh directory that
# would spawn a second daemon with the default endpoint before ours starts.

# --- Phase 1: a real sealed call over the LAN -------------------------------
if [[ "$PHASE" == "1" || "$PHASE" == "all" ]]; then
    CURRENT_PHASE="phase1"
    RESULT_PHASE=2
    say ""
    say "== Phase 1: sealed LAN call =="
    # Create the commune while the daemon is offline, then bring the same
    # data dir online so --online binds the configured listen address. A
    # guild created after --online has no saved intent at resume time.
    start_pc setup 0
    cli_pc guild create "$GUILD" >/dev/null
    cli_pc channel create "$GUILD" "$CHANNEL" --voice >/dev/null
    stop_pc
    start_pc phase1 1
    start_laptop phase1

    PC_PEER=$(cli_pc id | sed -n 's/^peer: //p')
    [[ -n "$PC_PEER" ]] || phase_fail "PC had no peer id" 2
    INVITE=$(cli_pc guild invite "$GUILD" --peer "/ip4/$PC_IP/tcp/$PORT/p2p/$PC_PEER")
    [[ -n "$INVITE" ]] || phase_fail "empty invite" 2
    ( umask 077; printf '%s' "$INVITE" >"$WORK/invite.txt" )
    unset INVITE
    "${SCP[@]}" "$WORK/invite.txt" "$LAPTOP_HOST:$LAPTOP_DIR/invite.txt"
    rm -f "$WORK/invite.txt"

    say "  laptop joining the commune (fixed listen $LAPTOP_IP:$LAPTOP_PORT)"
    ssh_l "timeout 45 '$LAPTOP_PROBE' --socket '$LAPTOP_SOCK' --join-invite-file '$LAPTOP_DIR/invite.txt' --listen '/ip4/$LAPTOP_IP/tcp/$LAPTOP_PORT'" \
        >/dev/null 2>>"$OUT_DIR/phase1-laptop-join.err" \
        || phase_fail "laptop could not join the commune" 2
    ssh_l "rm -f '$LAPTOP_DIR/invite.txt'" >/dev/null 2>&1 || true

    say "  both joining voice #$CHANNEL (PC first, laptop late-joins)"
    cli_pc voice "$GUILD" join "$CHANNEL" >/dev/null 2>>"$OUT_DIR/phase1-pc-join.err" \
        || phase_fail "PC voice join failed" 2
    cli_l "voice '$GUILD' join '$CHANNEL'" >/dev/null 2>>"$OUT_DIR/phase1-laptop-join.err" \
        || phase_fail "laptop voice join failed" 2

    wait_phase_stats 1 phase1 2
    say "  Phase 1 PASS"
fi

# --- Phase 2: restart the PC daemon, rejoin, converge ----------------------
if [[ "$PHASE" == "2" || "$PHASE" == "all" ]]; then
    CURRENT_PHASE="phase2"
    RESULT_PHASE=3

    if [[ "$PHASE" == "2" ]]; then
        # A PHASE=2-only run starts from a fresh call; the restart is the
        # subject, so bring the call up first.
        say ""
        say "== Phase 2: setting up a fresh sealed call =="
        start_pc setup 0
        cli_pc guild create "$GUILD" >/dev/null
        cli_pc channel create "$GUILD" "$CHANNEL" --voice >/dev/null
        stop_pc
        start_pc phase2a 1
        start_laptop phase2a
        PC_PEER=$(cli_pc id | sed -n 's/^peer: //p')
        INVITE=$(cli_pc guild invite "$GUILD" --peer "/ip4/$PC_IP/tcp/$PORT/p2p/$PC_PEER")
        [[ -n "$INVITE" ]] || phase_fail "empty invite" 3
        ( umask 077; printf '%s' "$INVITE" >"$WORK/invite.txt" )
        unset INVITE
        "${SCP[@]}" "$WORK/invite.txt" "$LAPTOP_HOST:$LAPTOP_DIR/invite.txt"
        rm -f "$WORK/invite.txt"
        say "  laptop joining the commune (fixed listen $LAPTOP_IP:$LAPTOP_PORT)"
        ssh_l "timeout 45 '$LAPTOP_PROBE' --socket '$LAPTOP_SOCK' --join-invite-file '$LAPTOP_DIR/invite.txt' --listen '/ip4/$LAPTOP_IP/tcp/$LAPTOP_PORT'" \
            >/dev/null 2>>"$OUT_DIR/phase2-laptop-join.err" \
            || phase_fail "laptop could not join the commune" 3
        ssh_l "rm -f '$LAPTOP_DIR/invite.txt'" >/dev/null 2>&1 || true
        cli_pc voice "$GUILD" join "$CHANNEL" >/dev/null \
            || phase_fail "PC voice join failed" 3
        cli_l "voice '$GUILD' join '$CHANNEL'" >/dev/null \
            || phase_fail "laptop voice join failed" 3
        wait_phase_stats 2a phase2a 3
    fi

    say ""
    say "== Phase 2: restart the PC daemon and converge =="
    PC_LOG_OFFSET=0
    [[ -f "$PC_DIR/daemon.log" ]] && PC_LOG_OFFSET=$(wc -c <"$PC_DIR/daemon.log")
    LAPTOP_LOG_OFFSET=$(ssh_l "wc -c <'$LAPTOP_LOG' 2>/dev/null || echo 0")

    say "  stopping the PC daemon"
    stop_pc
    sleep 1
    say "  starting the PC daemon again on the same data dir and port"
    start_pc phase2 1

    say "  PC rejoining voice #$CHANNEL"
    cli_pc voice "$GUILD" join "$CHANNEL" >/dev/null 2>>"$OUT_DIR/phase2-pc-rejoin.err" \
        || phase_fail "PC voice rejoin failed" 3

    wait_phase_stats 2 phase2 3
    say "  waiting for the repair window to settle"
    sleep 5
    scan_window 2 "$PC_LOG_OFFSET" "$LAPTOP_LOG_OFFSET"
    say "  Phase 2 PASS"
fi

say ""
say "== all requested phases passed =="
RESULT=0
