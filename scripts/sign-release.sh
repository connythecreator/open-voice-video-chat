#!/usr/bin/env bash
# Produce SHA256SUMS and a detached signature over it for a release directory.
#
# The script never creates a key and never invents a signature. If no usable
# signing key is present it writes SHA256SUMS, prints the exact command the
# maintainer must run, and exits non-zero so an unsigned release cannot pass
# silently.
#
# Usage:
#   scripts/sign-release.sh [RELEASE_DIR]
#   OVVC_RELEASE_DIR=dist/release scripts/sign-release.sh
#   OVVC_SIGN_BACKEND=gpg scripts/sign-release.sh dist/release
#   OVVC_SIGN_BACKEND=minisign MINISIGN_SECRET_KEY=... scripts/sign-release.sh
#
# Backends:
#   minisign  writes SHA256SUMS.minisig and needs MINISIGN_SECRET_KEY, or the
#             default ~/.minisign/minisign.key
#   gpg       writes an armored detached signature SHA256SUMS.asc and uses
#             OVVC_GPG_KEY when set, otherwise the default secret key
#
# SHA256SUMS layout is one line per artifact in the format sha256sum writes:
#   <64 lowercase hex digits><two spaces><file name>
# It covers every regular file in RELEASE_DIR except SHA256SUMS and the
# signature files themselves. The signature is detached and covers
# SHA256SUMS only; verifying it plus SHA256SUMS covers every artifact.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

release_dir="${1:-${OVVC_RELEASE_DIR:-$ROOT/dist/release}}"
backend="${OVVC_SIGN_BACKEND:-auto}"

if [ ! -d "$release_dir" ]; then
    echo "error: release directory not found: $release_dir" >&2
    echo "  build artifacts first, for example:" >&2
    echo "    scripts/build-musl.sh" >&2
    echo "    mkdir -p dist/release && cp dist/musl/*/* dist/release/" >&2
    exit 1
fi

mapfile -t artifacts < <(
    cd "$release_dir"
    find . -maxdepth 1 -type f -printf '%f\n' |
        LC_ALL=C sort |
        grep -Ev '^(SHA256SUMS|SHA256SUMS\.minisig|SHA256SUMS\.asc)$' || true
)

if [ "${#artifacts[@]}" -eq 0 ]; then
    echo "error: no artifacts in $release_dir" >&2
    exit 1
fi

(
    cd "$release_dir"
    sha256sum -- "${artifacts[@]}" > SHA256SUMS
)
echo "wrote $release_dir/SHA256SUMS over ${#artifacts[@]} artifact(s)" >&2

has_gpg_key() {
    if [ -n "${OVVC_GPG_KEY:-}" ]; then
        gpg --list-secret-keys --with-colons -- "$OVVC_GPG_KEY" 2>/dev/null |
            grep -q '^sec:'
    else
        gpg --list-secret-keys --with-colons 2>/dev/null | grep -q '^sec:'
    fi
}

minisign_key_path="${MINISIGN_SECRET_KEY:-$HOME/.minisign/minisign.key}"

choose_backend() {
    case "$backend" in
        minisign|gpg) return 0 ;;
        auto)
            if command -v minisign >/dev/null 2>&1 && [ -f "$minisign_key_path" ]; then
                backend=minisign
            elif command -v gpg >/dev/null 2>&1 && has_gpg_key; then
                backend=gpg
            else
                backend=none
            fi
            ;;
        *)
            echo "error: OVVC_SIGN_BACKEND must be auto, minisign or gpg" >&2
            exit 1
            ;;
    esac
}

choose_backend

case "$backend" in
    minisign)
        if ! command -v minisign >/dev/null 2>&1; then
            echo "error: OVVC_SIGN_BACKEND=minisign but minisign is not installed" >&2
            exit 1
        fi
        if [ ! -f "$minisign_key_path" ]; then
            echo "error: no minisign secret key at $minisign_key_path" >&2
            echo "  create one (once, keep the secret key offline):" >&2
            echo "    minisign -G -p ovvc-release.pub -s ovvc-release.key" >&2
            echo "  then sign with:" >&2
            echo "    MINISIGN_SECRET_KEY=$PWD/ovvc-release.key $0 $release_dir" >&2
            exit 2
        fi
        (
            cd "$release_dir"
            minisign -S -s "$minisign_key_path" -m SHA256SUMS
        )
        echo "wrote $release_dir/SHA256SUMS.minisig" >&2
        echo "verify with: minisign -Vm SHA256SUMS -p ovvc-release.pub" >&2
        ;;
    gpg)
        if ! command -v gpg >/dev/null 2>&1; then
            echo "error: OVVC_SIGN_BACKEND=gpg but gpg is not installed" >&2
            exit 1
        fi
        if ! has_gpg_key; then
            echo "error: no GPG secret key available" >&2
            echo "  create one (once, keep the secret key offline):" >&2
            echo "    gpg --quick-generate-key 'OVVC release <you@example.org>' ed25519 sign 2y" >&2
            echo "  then sign with:" >&2
            echo "    OVVC_SIGN_BACKEND=gpg $0 $release_dir" >&2
            echo "  or select a specific key with OVVC_GPG_KEY=<KEYID>" >&2
            exit 2
        fi
        gpg_args=(--batch --yes --armor --detach-sign
            --output "$release_dir/SHA256SUMS.asc")
        if [ -n "${OVVC_GPG_KEY:-}" ]; then
            gpg_args+=(--local-user "$OVVC_GPG_KEY")
        fi
        gpg "${gpg_args[@]}" "$release_dir/SHA256SUMS"
        echo "wrote $release_dir/SHA256SUMS.asc" >&2
        echo "verify with: gpg --verify SHA256SUMS.asc SHA256SUMS" >&2
        ;;
    none)
        echo "error: no signing key available; SHA256SUMS was written but not signed" >&2
        echo "  create a key once, then rerun this script." >&2
        echo "  GPG:" >&2
        echo "    gpg --quick-generate-key 'OVVC release <you@example.org>' ed25519 sign 2y" >&2
        echo "    OVVC_SIGN_BACKEND=gpg $0 $release_dir" >&2
        echo "  minisign:" >&2
        echo "    minisign -G -p ovvc-release.pub -s ovvc-release.key" >&2
        echo "    MINISIGN_SECRET_KEY=$PWD/ovvc-release.key OVVC_SIGN_BACKEND=minisign $0 $release_dir" >&2
        exit 2
        ;;
esac
