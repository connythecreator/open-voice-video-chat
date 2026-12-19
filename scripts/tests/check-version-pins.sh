#!/usr/bin/env bash
# Fixture test for scripts/check-version-pins.sh.
#
# Builds a small two-repo tree, proves a matching pin passes, proves a changed
# pin fails, and proves --only ignores the other repo and its missing root.
set -euo pipefail

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/docs" "$root/one/src" "$root/two/src"
{
    printf '```pins\n'
    printf 'A=1 one\n'
    printf 'B=2 two\n'
    printf '```\n'
} >"$root/docs/VERSIONS.md"
printf 'const A: &str = "1";\n' >"$root/one/src/lib.rs"
printf 'const B: &str = "2";\n' >"$root/two/src/lib.rs"

script="$(dirname "$0")/../check-version-pins.sh"

"$script" --doc "$root/docs/VERSIONS.md" \
    --root "one=$root/one" --root "two=$root/two"

sed -i 's/A=1/A=3/' "$root/docs/VERSIONS.md"
if "$script" --doc "$root/docs/VERSIONS.md" \
    --root "one=$root/one" --root "two=$root/two"; then
    echo "mismatch was not caught" >&2
    exit 1
fi

# Restore the match, then prove --only ignores the other repo and its root.
sed -i 's/A=3/A=1/' "$root/docs/VERSIONS.md"
"$script" --doc "$root/docs/VERSIONS.md" \
    --root "one=$root/one" --only one

if "$script" --doc "$root/docs/VERSIONS.md" \
    --root "one=$root/one" --only nope; then
    echo "--only with no matching repo was accepted" >&2
    exit 1
fi

echo "fixture checks passed"
