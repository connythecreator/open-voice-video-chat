#!/usr/bin/env bash
# Start the ovvc GUI. The GUI finds and starts the sibling daemon in bin/.
set -euo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

# WSL does not preserve the execute bit on /mnt/c, so the binaries under a
# Windows drive cannot be exec'd. Send the user to the installed launcher.
case "$here" in
  /mnt/[A-Za-z]/*)
    if [ -x "$HOME/.local/bin/ovvc-friend" ]; then
      exec "$HOME/.local/bin/ovvc-friend" "$@"
    fi
    printf 'error: this copy is on a Windows drive, where WSL does not preserve the execute bit.\n' >&2
    printf 'extract the tarball in your WSL home and install it there:\n' >&2
    printf '  cd ~ && tar xzf ovvc-friend-linux-x86_64.tar.gz\n' >&2
    printf '  cd ovvc-friend-linux-x86_64 && bash install.sh\n' >&2
    printf 'then start it with: ~/.local/bin/ovvc-friend\n' >&2
    exit 1
    ;;
esac

exec "$here/bin/ovvc-gui" "$@"
