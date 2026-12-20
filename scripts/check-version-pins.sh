#!/usr/bin/env bash
#
# Verify that every pinned protocol/format version in docs/VERSIONS.md still
# matches the constant in the owning repository.
#
# The `pins` block in docs/VERSIONS.md is the single source of truth. Each line
# is `NAME=VALUE REPO`, where REPO names the checkout root passed with --root.
# Run before tagging a release; exits non-zero on any mismatch or missing
# constant.
#
# Usage:
#   scripts/check-version-pins.sh [--doc <path>] [--root <repo>=<dir>]... [--only <repo>]
#
#   --only checks one repository's pins and requires only that repository's
#   root. Without it, every repository named in the pins block needs a root.
#
# Examples:
#   scripts/check-version-pins.sh \
#     --doc docs/VERSIONS.md \
#     --root ovvc=. --root ovvc-utils=../ovvc-utils \
#     --root ovvc-sdk=../ovvc-sdk --root ovvc-server=../ovvc-server
#
#   ../ovvc/scripts/check-version-pins.sh \
#     --doc ../ovvc/docs/VERSIONS.md --root ovvc-utils=. --only ovvc-utils

set -euo pipefail

SCRIPT_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
DOC="$SCRIPT_ROOT/docs/VERSIONS.md"
ONLY=""
declare -A ROOTS=()

usage() {
    sed -n '2,29p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --doc)
            [[ $# -ge 2 ]] || { echo "--doc needs a path" >&2; exit 2; }
            DOC="$2"
            shift 2
            ;;
        --root)
            [[ $# -ge 2 ]] || { echo "--root needs <repo>=<dir>" >&2; exit 2; }
            spec="$2"
            if [[ "$spec" != *=* ]]; then
                echo "invalid --root '$spec': expected <repo>=<dir>" >&2
                exit 2
            fi
            ROOTS["${spec%%=*}"]="${spec#*=}"
            shift 2
            ;;
        --only)
            [[ $# -ge 2 ]] || { echo "--only needs a repo name" >&2; exit 2; }
            ONLY="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

[[ -f "$DOC" ]] || { echo "missing $DOC" >&2; exit 1; }

# Extract NAME=VALUE REPO lines from the ```pins fenced block.
mapfile -t pins < <(awk '
    /^```pins$/ { inblock = 1; next }
    /^```$/ && inblock { inblock = 0; next }
    inblock && NF { print }
' "$DOC")

[[ ${#pins[@]} -gt 0 ]] || { echo "no pins block found in $DOC" >&2; exit 1; }

fail=0
checked=0
selected=0

for pin in "${pins[@]}"; do
    name="${pin%%=*}"
    rest="${pin#*=}"

    if [[ "$rest" != *" "* ]]; then
        printf 'MALFORMED %-28s expected "NAME=VALUE REPO", got %s\n' \
            "$name" "$pin" >&2
        fail=1
        continue
    fi

    want="${rest%% *}"
    repo="${rest#* }"

    if [[ -n "$ONLY" && "$repo" != "$ONLY" ]]; then
        continue
    fi
    selected=$((selected + 1))

    root="${ROOTS[$repo]:-}"
    if [[ -z "$root" ]]; then
        printf 'MISSING ROOT %-24s no --root %s=<dir> given\n' "$repo" "$repo" >&2
        fail=1
        continue
    fi
    if [[ ! -d "$root" ]]; then
        printf 'MISSING ROOT %-24s %s is not a directory\n' "$repo" "$root" >&2
        fail=1
        continue
    fi

    hits="$(grep -rn --include=*.rs -E "const[[:space:]]+${name}[[:space:]]*:" "$root" || true)"
    if [[ -z "$hits" ]]; then
        printf 'MISSING  %-28s no const in %s (%s)\n' "$name" "$repo" "$root" >&2
        fail=1
        continue
    fi

    while IFS= read -r line; do
        file="${line%%:*}"
        restline="${line#*:}"
        got="$(printf '%s' "$restline" \
            | sed -E 's/^[^=]*=[[:space:]]*//; s/;[[:space:]]*$//; s/^"//; s/"$//' \
            | xargs)"
        checked=$((checked + 1))
        if [[ "$got" != "$want" ]]; then
            printf 'MISMATCH %-28s %s:%s wants %s, found %s\n' \
                "$name" "$file" "${restline%%:*}" "$want" "$got" >&2
            fail=1
        fi
    done <<< "$hits"
done

if [[ -n "$ONLY" && $selected -eq 0 ]]; then
    echo "no pins for repo $ONLY in $DOC" >&2
    exit 1
fi

if [[ $fail -ne 0 ]]; then
    echo "version pin check FAILED" >&2
    exit 1
fi

echo "version pin check passed: ${#pins[@]} pins, ${checked} constant(s)"
