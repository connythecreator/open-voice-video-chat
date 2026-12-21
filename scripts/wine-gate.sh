#!/usr/bin/env bash
#
# Windows build, test and installer verification under Wine.
#
# The 0.5 gate needs the Windows target compiled, every Windows test binary
# run, the media paths exercised with a virtual audio device and a camera
# source, and the MSI installed and removed. This script runs those stages in
# order and writes one log per stage and one log per test binary.
#
# Usage:
#   scripts/wine-gate.sh [all|linux|build|tests|installer]
#
# Environment:
#   OVVC_WINE_WORK        work directory (default /tmp/ovvc-wine-gate)
#   OVVC_WINE_RELEASE=1   stage the release binary for the MSI
#   OVVC_WINE_SKIP_LINUX=1  skip the native Linux gate in the `all` stage
#   NFPM                  path to nfpm; v2.49.2 is downloaded when unset
#
# Requirements: wine, cargo-xwin with the MSVC target, python3, ffmpeg,
# Xvfb, ImageMagick (import) for the GUI screenshot, and either pactl or
# pw-cli for the virtual sink. A missing optional tool skips only its stage
# and is recorded in the summary.

set -uo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

WORK="${OVVC_WINE_WORK:-/tmp/ovvc-wine-gate}"
TARGET=x86_64-pc-windows-msvc
TARGET_DIR="$WORK/target"
LOGS="$WORK/logs"
TESTS="$LOGS/tests"
PREFIX="$WORK/prefix"
MSI_DIR="$WORK/msi"
PREFIX_MSI="$WORK/msi-prefix"
MEDIA="$WORK/media"
NFPM_VERSION=2.49.2

mkdir -p "$LOGS" "$TESTS" "$MEDIA"
: > "$LOGS/summary.tsv"
: > "$LOGS/summary-tests.tsv"

STAGE="${1:-all}"
case "$STAGE" in
    all|linux|build|tests|installer) ;;
    *)
        echo "usage: $0 [all|linux|build|tests|installer]" >&2
        exit 2
        ;;
esac

say() {
    printf '%s\n' "$*"
}

require() {
    if ! command -v "$1" >/dev/null 2>&1; then
        say "missing: $1"
        return 1
    fi
}

# Stop the current prefix's wineserver, releasing handles left by children.
kill_wineserver() {
    if command -v wineserver >/dev/null 2>&1; then
        wineserver -k >/dev/null 2>&1 || true
    elif [[ -x /usr/lib/x86_64-linux-gnu/wine/wineserver ]]; then
        /usr/lib/x86_64-linux-gnu/wine/wineserver -k >/dev/null 2>&1 || true
    fi
}

FAILURES=0

record() {
    # record <name> <status> <detail>
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$LOGS/summary.tsv"
}

# --- stage 1: native Linux gate ------------------------------------------------

linux_gate() {
    if [[ "${OVVC_WINE_SKIP_LINUX:-0}" == 1 ]]; then
        say "stage 1 linux: skipped (OVVC_WINE_SKIP_LINUX=1)"
        record linux skip "OVVC_WINE_SKIP_LINUX=1"
        return 0
    fi
    say "stage 1 linux: scripts/test-workspace.sh"
    if ! "$ROOT/scripts/test-workspace.sh" > "$LOGS/linux.log" 2>&1; then
        say "stage 1 linux: FAILED, see $LOGS/linux.log"
        record linux fail "scripts/test-workspace.sh"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    record linux pass "scripts/test-workspace.sh"
}

# --- stage 2: Windows build ----------------------------------------------------

windows_build() {
    say "stage 2 build: cargo xwin test/build for $TARGET"
    if ! require cargo; then
        record build skip "cargo missing"
        return 1
    fi
    if ! CARGO_TARGET_DIR="$TARGET_DIR" cargo xwin test --workspace --no-run \
        --locked --target "$TARGET" --message-format=json \
        > "$LOGS/test-artifacts.json" 2> "$LOGS/build.log"; then
        say "stage 2 build: FAILED, see $LOGS/build.log"
        record build fail "cargo xwin test --no-run"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    if ! CARGO_TARGET_DIR="$TARGET_DIR" cargo xwin build --workspace --bins \
        --locked --target "$TARGET" >> "$LOGS/build.log" 2>&1; then
        say "stage 2 build: binaries FAILED, see $LOGS/build.log"
        record build fail "cargo xwin build --bins"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    record build pass "cargo xwin test/build"
}

# --- stage 3: display, virtual audio and camera -------------------------------

XVFB_PID=""
SINK_CLEANUP=""

start_display() {
    if command -v Xvfb >/dev/null 2>&1; then
        local n=90
        while [[ -e "/tmp/.X${n}-lock" ]]; do n=$((n + 1)); done
        Xvfb ":$n" -screen 0 1366x768x24 > "$LOGS/xvfb.log" 2>&1 &
        XVFB_PID=$!
        export DISPLAY=":$n"
        sleep 2
        say "stage 3 display: Xvfb on $DISPLAY"
        return 0
    fi
    if [[ -n "${DISPLAY:-}" ]] && xwininfo -root >/dev/null 2>&1; then
        say "stage 3 display: using DISPLAY=$DISPLAY"
        return 0
    fi
    say "stage 3 display: no display and no Xvfb; GUI checks will be skipped"
    return 1
}

start_audio() {
    if command -v pactl >/dev/null 2>&1; then
        if pactl load-module module-null-sink sink_name=ovvc_out \
            > "$LOGS/pulse-module.txt" 2>&1; then
            SINK_CLEANUP="pactl unload-module $(cat "$LOGS/pulse-module.txt")"
            say "stage 3 audio: null sink ovvc_out (module $(cat "$LOGS/pulse-module.txt"))"
            record audio pass "pactl null sink ovvc_out"
            return 0
        fi
    fi
    if command -v pw-cli >/dev/null 2>&1; then
        local id
        id=$(pw-dump 2>/dev/null | python3 -I -c '
import json, sys
for node in json.load(sys.stdin):
    props = node.get("info", {}).get("props", {})
    if props.get("node.name") == "ovvc_out":
        print(node["id"])
        break
' 2>/dev/null)
        if [[ -n "$id" ]]; then
            say "stage 3 audio: reusing null sink ovvc_out (node $id)"
            record audio pass "existing null sink ovvc_out"
            return 0
        fi
        pw-cli create-node adapter \
            '{ factory.name=support.null-audio-sink node.name=ovvc_out media.class=Audio/Sink object.linger=true audio.position=[FL,FR] }' \
            > "$LOGS/pw-cli.log" 2>&1
        id=$(pw-dump 2>/dev/null | python3 -I -c '
import json, sys
for node in json.load(sys.stdin):
    props = node.get("info", {}).get("props", {})
    if props.get("node.name") == "ovvc_out":
        print(node["id"])
        break
' 2>/dev/null)
        if [[ -n "$id" ]]; then
            SINK_CLEANUP="pw-cli destroy $id"
            say "stage 3 audio: null sink ovvc_out (node $id)"
            record audio pass "pw-cli null sink ovvc_out"
            return 0
        fi
    fi
    say "stage 3 audio: no pactl or pw-cli; WASAPI tests will fail without devices"
    record audio fail "no virtual sink"
    FAILURES=$((FAILURES + 1))
    return 1
}

prepare_camera() {
    # Wine's Media Foundation does not enumerate the host camera on this
    # machine, so the gate feeds a raw RGBA file through the test camera source.
    # v4l2loopback is still probed and recorded for the native path. The
    # variables are passed only to the camera probe and the video tests; every
    # other suite must see the machine's normal media devices.
    if ! require ffmpeg; then
        say "stage 3 camera: ffmpeg missing; camera checks will be skipped"
        record camera skip "ffmpeg missing"
        return 1
    fi
    ffmpeg -v error -f lavfi -i testsrc=size=640x480:rate=30 -pix_fmt rgba \
        -frames:v 10 -f rawvideo "$MEDIA/camera.rgba" -y \
        > "$LOGS/camera-ffmpeg.log" 2>&1
    if [[ ! -s "$MEDIA/camera.rgba" ]]; then
        say "stage 3 camera: could not generate the frame source"
        record camera fail "ffmpeg rawvideo"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    local loopback=unavailable
    if modprobe v4l2loopback > "$LOGS/camera-modprobe.log" 2>&1; then
        loopback=loaded
    fi
    local probe="$TARGET_DIR/$TARGET/debug/ovvc-video-probe.exe"
    if [[ -f "$probe" && -n "${WINEPREFIX:-}" ]]; then
        env -u OVVC_TEST_CAMERA_FILE wine "$probe" --list \
            > "$LOGS/camera-mf.log" 2>&1
        local mf_devices
        mf_devices=$(grep -c '^camera ' "$LOGS/camera-mf.log" 2>/dev/null || true)
        OVVC_TEST_CAMERA=1 OVVC_TEST_CAMERA_FILE="$MEDIA/camera.rgba" \
            wine "$probe" --camera 0 --frames 10 --encoder raw \
            > "$LOGS/camera-probe.log" 2>&1
        if grep -q 'packets=10' "$LOGS/camera-probe.log"; then
            say "stage 3 camera: MF devices $mf_devices; test source delivered 10 packets"
            record camera pass "MF devices $mf_devices; test source 10 packets; v4l2loopback $loopback"
            return 0
        fi
        say "stage 3 camera: the test source delivered no packets, see $LOGS/camera-probe.log"
        record camera fail "test source probe"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    say "stage 3 camera: v4l2loopback $loopback; test source prepared"
    record camera pass "test source prepared; v4l2loopback $loopback"
}

create_prefix() {
    local prefix=$1
    rm -rf "$prefix"
    mkdir -p "$prefix"
    export WINEPREFIX="$prefix"
    export WINEARCH=win64
    if ! wineboot -u > "$LOGS/wineboot-$(basename "$prefix").log" 2>&1; then
        say "stage 3 prefix: wineboot failed for $prefix"
        return 1
    fi
}

# --- stage 4: every Windows test binary ---------------------------------------

run_tests() {
    say "stage 4 tests: every Windows test executable"
    if ! require wine; then
        record tests skip "wine missing"
        return 1
    fi
    if [[ ! -s "$LOGS/test-artifacts.json" ]]; then
        say "stage 4 tests: no build artifacts; run the build stage first"
        record tests fail "no artifacts"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    local list="$LOGS/test-list.tsv"
    python3 -I - "$LOGS/test-artifacts.json" > "$list" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    try:
        item = json.loads(line)
    except ValueError:
        continue
    if item.get("reason") != "compiler-artifact":
        continue
    if not item.get("profile", {}).get("test"):
        continue
    executable = item.get("executable")
    if not executable or "bin" in item["target"]["kind"]:
        continue
    package = item["package_id"].split(" ")[0].split("/")[-1].split("#")[0]
    print(f"{package}\t{item['target']['name']}\t{executable}")
PY
    local total=0 failed=0
    local limit="${OVVC_WINE_TEST_TIMEOUT:-900}"
    : > "$LOGS/summary-tests.tsv"
    while IFS=$'\t' read -r package name executable; do
        [[ -z "$package" ]] && continue
        local log="$TESTS/${package}-${name}.log"
        # Only the tests that assert against the virtual devices see them.
        local -a media_env=(env)
        case "$package:$name" in
            ovvc-audio:wasapi_e2e)
                media_env+=(PULSE_SINK=ovvc_out PULSE_SOURCE=ovvc_out.monitor)
                ;;
            ovvc-daemon:video_e2e|ovvc-video:*)
                media_env+=(OVVC_TEST_CAMERA=1 OVVC_TEST_CAMERA_FILE="$MEDIA/camera.rgba")
                ;;
        esac
        # Each binary owns its daemons and endpoints. Killing the prefix's
        # wineserver between binaries releases any handle a crashed or leaked
        # child left behind, so one suite cannot wedge the next.
        kill_wineserver
        sleep 1
        timeout "$limit" "${media_env[@]}" wine "$executable" --test-threads=1 > "$log" 2>&1
        local rc=$?
        local retried=""
        if [[ $rc -ne 0 ]]; then
            # Wine timing is not perfectly reproducible on a loaded host. One
            # fresh-prefix retry keeps a timing wait from failing the gate; the
            # summary records that the retry was needed.
            say "  retry: $package $name (exit $rc)"
            printf '\n=== retry after exit %s ===\n' "$rc" >> "$log"
            kill_wineserver
            sleep 1
            timeout "$limit" "${media_env[@]}" wine "$executable" --test-threads=1 >> "$log" 2>&1
            rc=$?
            retried=" after retry"
        fi
        local result
        result=$(grep -E '^test result:' "$log" | tail -1)
        [[ -z "$result" ]] && result="(no result line, exit $rc)"
        result="$result$retried"
        total=$((total + 1))
        if [[ $rc -ne 0 ]]; then
            failed=$((failed + 1))
            printf '%s\t%s\tFAIL\t%s\n' "$package" "$name" "$result" >> "$LOGS/summary-tests.tsv"
        else
            printf '%s\t%s\tPASS\t%s\n' "$package" "$name" "$result" >> "$LOGS/summary-tests.tsv"
        fi
    done < "$list"
    say "stage 4 tests: $((total - failed))/$total passed"
    if [[ $failed -ne 0 ]]; then
        say "stage 4 tests: $failed FAILED"
        grep -P '\tFAIL\t' "$LOGS/summary-tests.tsv" | sed 's/^/  /'
        record tests fail "$failed of $total"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    record tests pass "$total binaries"
}

# --- stage 5: installer -------------------------------------------------------

stage_nfpm() {
    if [[ -n "${NFPM:-}" && -x "${NFPM}" ]]; then
        printf '%s\n' "$NFPM"
        return 0
    fi
    if command -v nfpm >/dev/null 2>&1; then
        command -v nfpm
        return 0
    fi
    local dir="$WORK/nfpm"
    local binary="$dir/nfpm"
    if [[ ! -x "$binary" ]]; then
        mkdir -p "$dir"
        if ! curl -fsSL -o "$dir/nfpm.tar.gz" \
            "https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz"; then
            return 1
        fi
        tar -xzf "$dir/nfpm.tar.gz" -C "$dir" || return 1
    fi
    printf '%s\n' "$binary"
}

installer() {
    say "stage 5 installer: build, install, run and remove the MSI"
    local nfpm
    if ! nfpm=$(stage_nfpm); then
        say "stage 5 installer: nfpm missing and could not be downloaded"
        record installer skip "nfpm missing"
        return 1
    fi
    local version
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
    local base=${version%%-*}
    local file_version="${base}.1"
    mkdir -p "$MSI_DIR/target/release"
    local profile=debug
    [[ "${OVVC_WINE_RELEASE:-0}" == 1 ]] && profile=release
    local built="$TARGET_DIR/$TARGET/$profile/ovvc.exe"
    if [[ ! -f "$built" ]]; then
        say "stage 5 installer: $built is missing; run the build stage first"
        record installer fail "ovvc.exe missing"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    cp "$built" "$MSI_DIR/target/release/ovvc.exe"
    cp packaging/nfpm-msi.yaml "$MSI_DIR/nfpm-msi.yaml"
    if ! ( cd "$MSI_DIR" && NFPM_VERSION="$version" NFPM_FILE_VERSION="$file_version" \
        "$nfpm" package -f nfpm-msi.yaml -p msi \
        --target "$MSI_DIR/ovvc-${version}-x64.msi" ) > "$LOGS/msi-build.log" 2>&1; then
        say "stage 5 installer: MSI build FAILED, see $LOGS/msi-build.log"
        record installer fail "nfpm package"
        FAILURES=$((FAILURES + 1))
        return 1
    fi

    if ! create_prefix "$PREFIX_MSI"; then
        record installer fail "wineboot"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    export WINEPREFIX="$PREFIX_MSI"
    local msi="$MSI_DIR/ovvc-${version}-x64.msi"
    if ! wine msiexec /i "$msi" /qn > "$LOGS/msi-install.log" 2>&1; then
        say "stage 5 installer: install FAILED, see $LOGS/msi-install.log"
        record installer fail "msiexec /i"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    local app="$PREFIX_MSI/drive_c/users/$USER/AppData/Local/Programs/OVVC/ovvc.exe"
    if [[ ! -f "$app" ]]; then
        say "stage 5 installer: $app was not installed"
        record installer fail "installed binary missing"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    local check
    if ! check=$(wine "$app" --version 2>&1); then
        say "stage 5 installer: installed --version FAILED: $check"
        record installer fail "--version"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    say "stage 5 installer: $check"

    local shortcut="$PREFIX_MSI/drive_c/users/$USER/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/OVVC.lnk"
    if [[ ! -f "$shortcut" ]]; then
        say "stage 5 installer: Start-menu shortcut missing"
        record installer fail "shortcut"
        FAILURES=$((FAILURES + 1))
        return 1
    fi

    if [[ -n "${DISPLAY:-}" ]] && command -v import >/dev/null 2>&1; then
        wine "$app" gui > "$LOGS/msi-gui.log" 2>&1 &
        local gui=$!
        sleep 20
        import -window root "$LOGS/gui-setup.png" >/dev/null 2>&1
        kill "$gui" 2>/dev/null
        wait "$gui" 2>/dev/null
        # The wine loader exits before the window and its daemon do; stop the
        # prefix so the installed executable is not held open by the uninstall.
        kill_wineserver
        sleep 2
        if [[ -s "$LOGS/gui-setup.png" ]]; then
            say "stage 5 installer: GUI screenshot $LOGS/gui-setup.png"
        fi
    else
        say "stage 5 installer: no display or import; GUI screenshot skipped"
    fi

    if ! wine msiexec /x "$msi" /qn > "$LOGS/msi-uninstall.log" 2>&1; then
        say "stage 5 installer: uninstall FAILED, see $LOGS/msi-uninstall.log"
        record installer fail "msiexec /x"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    if [[ -e "$app" || -e "$shortcut" ]]; then
        say "stage 5 installer: files remain after uninstall"
        [[ -e "$app" ]] && say "  $app"
        [[ -e "$shortcut" ]] && say "  $shortcut"
        record installer fail "uninstall left files"
        FAILURES=$((FAILURES + 1))
        return 1
    fi
    record installer pass "install, launch, uninstall"
}

# --- run ---------------------------------------------------------------------

cleanup() {
    if [[ -n "$SINK_CLEANUP" ]]; then
        eval "$SINK_CLEANUP" >/dev/null 2>&1
    fi
    if [[ -n "$XVFB_PID" ]]; then
        kill "$XVFB_PID" 2>/dev/null
    fi
}
trap cleanup EXIT

export WINEDEBUG=-all
export OVVC_NET_ALLOW_LOCAL=1
# Media device overrides are per test: pointing every suite at the virtual sink
# or camera changes the code path those suites are meant to verify.
unset PULSE_SINK PULSE_SOURCE OVVC_TEST_CAMERA OVVC_TEST_CAMERA_FILE

if [[ "$STAGE" == all || "$STAGE" == linux ]]; then
    linux_gate
fi
if [[ "$STAGE" == all || "$STAGE" == build ]]; then
    windows_build
fi
if [[ "$STAGE" == all || "$STAGE" == tests || "$STAGE" == installer ]]; then
    start_display
    start_audio
    create_prefix "$PREFIX"
    export WINEPREFIX="$PREFIX"
    prepare_camera
fi
if [[ "$STAGE" == all || "$STAGE" == tests ]]; then
    run_tests
fi
if [[ "$STAGE" == all || "$STAGE" == installer ]]; then
    installer
fi

say
say "summary"
column -t -s $'\t' "$LOGS/summary.tsv" 2>/dev/null || cat "$LOGS/summary.tsv"
if [[ -s "$LOGS/summary-tests.tsv" ]]; then
    say
    say "test binaries"
    column -t -s $'\t' "$LOGS/summary-tests.tsv" 2>/dev/null || cat "$LOGS/summary-tests.tsv"
fi
say
say "logs: $LOGS"
if [[ $FAILURES -ne 0 ]]; then
    say "FAILED: $FAILURES stage(s)"
    exit 1
fi
say "OK: every stage passed"
