#!/usr/bin/env bash
#
# Run the whole workspace test suite the way the release gate requires.
#
# Two environment facts are not optional:
#   * the network address policy refuses loopback dials from untrusted sources
#     by default, and every two-daemon test uses loopback, so the tests need
#     OVVC_NET_ALLOW_LOCAL=1;
#   * the star/voice media e2e tests are timing-sensitive under parallel load,
#     so they run with --test-threads=1.
#
# A plain `cargo test --workspace` is not the gate for those two reasons.
#
# Usage:
#   scripts/test-workspace.sh              # full suite
#   scripts/test-workspace.sh -p ovvc-ipc  # extra cargo args are forwarded

set -uo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export OVVC_NET_ALLOW_LOCAL=1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

log="$(mktemp -t ovvc-test.XXXXXX.log)"
trap 'rm -f "$log"' EXIT

echo "cargo test --workspace --no-fail-fast -- --test-threads=1  (OVVC_NET_ALLOW_LOCAL=1)"
echo "target dir: $CARGO_TARGET_DIR"

cargo test --workspace --no-fail-fast "$@" -- --test-threads=1 2>&1 | tee "$log"
status=${PIPESTATUS[0]}

echo
awk '/^test result:/ {
    for (i = 1; i <= NF; i++) {
        if ($i == "passed;") passed += $(i-1)
        if ($i == "failed;") failed += $(i-1)
        if ($i == "ignored;") ignored += $(i-1)
    }
} END {
    printf "TOTAL passed=%d failed=%d ignored=%d\n", passed, failed, ignored
}' "$log"

if [[ $status -ne 0 ]]; then
    echo "FAIL: cargo exited $status" >&2
    grep -E "^(test result: FAILED|error: test failed|---- .* stdout ----)" "$log" | head -40 >&2
    exit "$status"
fi

if [[ "$(grep -c '^test result:' "$log")" -eq 0 ]]; then
    echo "FAIL: no test results were produced" >&2
    exit 1
fi

echo "OK: suite green"
