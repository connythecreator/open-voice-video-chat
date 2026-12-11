#!/usr/bin/env bash
#
# Verify that every pinned protocol/format version in docs/VERSIONS.md still
# matches the constant in the source tree.
#
# The `pins` block in docs/VERSIONS.md is the single source of truth.
# Run before tagging a release; exits non-zero on any mismatch or missing
# constant. Tests are excluded in the current window, so this is the mechanical
# guard against a silent wire change.

set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

DOC="docs/VERSIONS.md"
[[ -f "$DOC" ]] || { echo "missing $DOC" >&2; exit 1; }

# Extract NAME=VALUE lines from the ```pins fenced block.
mapfile -t pins < <(awk '
    /^```pins$/ { inblock = 1; next }
    /^```$/ && inblock { inblock = 0; next }
    inblock && NF { print }
' "$DOC")

[[ ${#pins[@]} -gt 0 ]] || { echo "no pins block found in $DOC" >&2; exit 1; }

fail=0
checked=0

for pin in "${pins[@]}"; do
    name="${pin%%=*}"
    want="${pin#*=}"

    # Find `const NAME: ... = VALUE;` anywhere in the crates tree.
    hits="$(grep -rn --include=*.rs -E "const[[:space:]]+${name}[[:space:]]*:" crates/ || true)"
    if [[ -z "$hits" ]]; then
        printf 'MISSING  %-28s no const in crates/\n' "$name" >&2
        fail=1
        continue
    fi

    while IFS= read -r line; do
        file="${line%%:*}"
        rest="${line#*:}"
        # Value is everything after the last '=' before the closing ';', with
        # surrounding whitespace and one layer of quotes removed.
        got="$(printf '%s' "$rest" \
            | sed -E 's/^[^=]*=[[:space:]]*//; s/;[[:space:]]*$//; s/^"//; s/"$//' \
            | xargs)"
        checked=$((checked + 1))
        if [[ "$got" != "$want" ]]; then
            printf 'MISMATCH %-28s %s:%s wants %s, found %s\n' \
                "$name" "$file" "${rest%%:*}" "$want" "$got" >&2
            fail=1
        fi
    done <<< "$hits"
done

if [[ $fail -ne 0 ]]; then
    echo "version pin check FAILED" >&2
    exit 1
fi

echo "version pin check passed: ${#pins[@]} pins, ${checked} constant(s)"
