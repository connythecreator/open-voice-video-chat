#!/usr/bin/env bash
# Compare a seeded OVVC app screenshot with the matching OpenPencil export.
#
# The design is accepted only when at least 99% of pixels match at the same
# resolution. Both images must be the same size and the same crop (window
# content only, no OS title bars or desktop background).
#
# Usage:
#   scripts/design/pixel-match.sh APP.png DESIGN.png [--min 0.99] [--diff out.png]
#
# Exit 0 when the match is at or above the threshold, 1 otherwise.

set -euo pipefail

app=""
design=""
minimum="0.99"
diff=""

while [ $# -gt 0 ]; do
    case "$1" in
        --min) minimum="$2"; shift 2 ;;
        --diff) diff="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,16p' "$0"; exit 0 ;;
        *)
            if [ -z "$app" ]; then app="$1"
            elif [ -z "$design" ]; then design="$1"
            else echo "unexpected argument: $1" >&2; exit 2
            fi
            shift ;;
    esac
done

if [ -z "$app" ] || [ -z "$design" ]; then
    echo "usage: $0 APP.png DESIGN.png [--min 0.99] [--diff out.png]" >&2
    exit 2
fi
for command in identify compare convert; do
    command -v "$command" >/dev/null || { echo "missing $command (ImageMagick)" >&2; exit 2; }
done

app_size=$(identify -format '%wx%h' "$app")
design_size=$(identify -format '%wx%h' "$design")
if [ "$app_size" != "$design_size" ]; then
    echo "size mismatch: app=$app_size design=$design_size" >&2
    echo "export the design at the app screenshot's resolution" >&2
    exit 2
fi

width=${app_size%x*}
height=${app_size#*x}
pixels=$((width * height))

# AE counts any pixel whose RGBA differs. compare exits 1 when the images
# differ, so capture the metric and tolerate the status.
ae_raw=$(compare -metric AE "$app" "$design" null: 2>&1 || true)
# ImageMagick prints "COUNT (NORMALIZED)" and switches to scientific notation
# for large counts; the first field as an integer is the pixel count.
ae=$(printf '%s\n' "$ae_raw" | awk '{printf "%.0f", $1}')
if ! [[ "$ae" =~ ^[0-9]+$ ]]; then
    echo "could not read the AE metric: $ae_raw" >&2
    exit 2
fi

if [ -n "$diff" ]; then
    compare "$app" "$design" "$diff" >/dev/null 2>&1 || true
fi

match=$(awk -v ae="$ae" -v total="$pixels" 'BEGIN { printf "%.6f", 1 - (ae / total) }')
percent=$(awk -v m="$match" 'BEGIN { printf "%.2f", m * 100 }')
status=PASS
if ! awk -v m="$match" -v min="$minimum" 'BEGIN { exit !(m >= min) }'; then
    status=FAIL
fi

printf '%s %sx%s match=%s%% (AE=%s / %s, minimum=%s%%)\n' \
    "$status" "$width" "$height" "$percent" "$ae" "$pixels" \
    "$(awk -v m="$minimum" 'BEGIN { printf "%.2f", m * 100 }')"
[ "$status" = PASS ]
