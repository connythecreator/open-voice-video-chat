#!/usr/bin/env bash
# Audit that claimed features are reachable from the shipped binaries.
#
# This is deliberately not a unit-test run. It builds the documented feature
# combinations, starts real processes, runs the user-facing commands and the
# real device probe, and fails when a feature is only reachable from a library
# test or a stub backend.
set -euo pipefail

cd "$(dirname "$0")/.."

fail=0
skip_live_audio=${OVVC_SKIP_LIVE_AUDIO:-0}
step() { printf '\n== %s ==\n' "$*"; }
ok() { printf 'ok: %s\n' "$*"; }
bad() { printf 'FAIL: %s\n' "$*" >&2; fail=1; }

step "default workspace build"
if cargo check --workspace --all-targets; then ok "default workspace"; else bad "default workspace"; fi

step "lean daemon build"
if cargo check -p ovvc-daemon --no-default-features; then ok "lean daemon"; else bad "lean daemon"; fi

step "audio probe, null backend"
if cargo run -q -p ovvc-audio --features probe --bin ovvc-audio-probe -- --backend null --seconds 1; then
    ok "null audio probe"
else
    bad "null audio probe"
fi

step "media and E2EE scenarios"
if cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1; then
    ok "two-daemon WebRTC + E2EE"
else
    bad "two-daemon WebRTC + E2EE"
fi
if cargo test -p ovvc-daemon --test audio_e2e -- --test-threads=1; then
    ok "two-daemon libp2p fallback + E2EE"
else
    bad "two-daemon libp2p fallback + E2EE"
fi


step "live daemon feature and device probe"
if [ "$skip_live_audio" = "1" ]; then
    # The live branch opens the capture device, so it is skipped whole when the
    # caller is using the machine for a call. The null probe, the two-daemon
    # tests and config validation still run above and below.
    echo "skip: live audio"
elif command -v pw-cli >/dev/null 2>&1; then
    # shellcheck disable=SC1091
    source scripts/audio-dev-env.sh
    if cargo build -p ovvc-daemon --features pipewire; then
        ok "daemon builds with pipewire"
    else
        bad "daemon pipewire feature build"
    fi
    if cargo run -q -p ovvc-audio --features pipewire,probe --bin ovvc-audio-probe -- \
        --backend pipewire --seconds 1 --play
    then
        ok "live PipeWire probe"
    else
        bad "live PipeWire probe"
    fi
else
    bad "no PipeWire session; live audio cannot be verified on this machine"
fi

step "config path selects the documented backend"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"
printf '[audio]\nbackend = "pipewire"\n[media]\ntransport = "webrtc"\n' > "$tmp/config.toml"
if OVVC_CONFIG_DIR="$tmp" OVVC_SYSTEM_CONFIG="$tmp/system.toml" \
    cargo run -q -p ovvc-cli -- config validate
then
    ok "config accepts the live backend and WebRTC transport"
else
    bad "config validation for the live path"
fi

step "result"
if [ "$fail" -ne 0 ]; then
    echo "feature wiring audit failed" >&2
    exit 1
fi
echo "feature wiring audit passed"
