#!/usr/bin/env bash
# Run already-built binaries in the pair integration fixture, not on the host.
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd -P)
bins=$(cd -- "${1:-target/debug}" && pwd -P)
test -x "$bins/atmd" && test -x "$bins/atm"
run=$(mktemp -d /var/tmp/atm-pair.XXXXXX)
trap 'rmdir -- "$run/masked" "$run"' EXIT
mkdir "$run/masked"

# Capabilities here belong only to the new user/network/mount namespaces.
# peer_pair.py drops all of them before starting either atmd.
unshare --map-current-user --keep-caps --net --pid --fork --mount-proc --kill-child -- \
    env -i PATH=/usr/local/bin:/usr/bin:/bin HOME="$run" TMPDIR="$run" LANG=C.UTF-8 PYTHONDONTWRITEBYTECODE=1 \
    /bin/bash --noprofile --norc -c '
        set -eu
        mount --bind "$HOME/masked" /tmp
        if test -d /run/user; then mount --bind "$HOME/masked" /run/user; fi
        printf "private namespaces: %s %s\n" "$(readlink /proc/self/ns/net)" "$(readlink /proc/self/ns/pid)"
        export ATM_PEER_TEST_SEALED=1
        exec setsid python3 "$1/peer_pair.py" "$2" "$3"
    ' peer-pair "$here" "$bins" "${2:-pair}"
