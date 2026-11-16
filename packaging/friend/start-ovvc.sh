#!/usr/bin/env bash
# Start the ovvc GUI. The GUI finds and starts the sibling daemon in bin/.
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
exec "$here/bin/ovvc-gui" "$@"
