# Sourced by scripts/chat-demo.sh and scripts/chat-live.sh. Their private tmux server runs nothing of the owner's:
# his tmux config, hooks and keys run the live ATM by bare name (his prefix-a pops up `atm --pick`; his
# ~/.config/atm/tmux-bindings.conf binds keys to `atm spawn` and `new-window "atm chat"`, run by the tmux server
# itself, where no guard sees them).
#
# demo_scrub_git: clears every GIT_* variable, so git works on the repo it is pointed at (GIT_DIR, GIT_WORK_TREE,
# GIT_INDEX_FILE and the like would send it to another).
# demo_tmux_conf CONF: writes the server's config, scripts/demo-tmux.conf: fixed text in the repo, options and keys
# that only move between panes. tmux started with -f reads it alone, neither ~/.tmux.conf nor /etc/tmux.conf, and
# nothing of the owner's tmux configuration is read at run time. Fails, printing them, if the demo's tmux finds
# errors in it: started with -f, tmux shows them only over the first pane a client sees. Run it before anything else
# of the demo starts.
# demo_kill PID EXE: ends PID (SIGTERM) only while it is still EXE, and this script's child or a process started on
# this ATM_CORE_HOME. A saved PID outlives its process (bash reaps a background child on its own), so the check and
# the signal go through one pidfd: a PID reused meanwhile is never signalled.
# demo_tmux SOCKET CONF BIN ARGS...: tmux on SOCKET, the server (when this starts it) with a clean environment: no
# ATM_SOCKET, no GIT_*, PATH with BIN (this build's atm) first and nothing of the owner's after it. The display's
# own variables are kept (WAYLAND_DISPLAY, XDG_RUNTIME_DIR, DISPLAY): the chat reads a pasted picture off the
# clipboard with wl-paste or xclip. Nothing of ATM reads them.

DEMO_TMUX_CONF=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/demo-tmux.conf
# Where the demo's tmux, and all it runs, are found: after this build's atm, nothing of the owner's.
DEMO_PATH=/usr/local/bin:/usr/bin:/bin

demo_scrub_git() {
  local name
  for name in $(compgen -e); do
    case $name in GIT_*) unset "$name" ;; esac
  done
}

demo_kill() {
  python3 -I - "$1" "$2" "$$" "$ATM_CORE_HOME" <<'PY'
import os, signal, sys
pid, exe, parent, home = int(sys.argv[1]), os.path.realpath(sys.argv[2]), sys.argv[3], sys.argv[4]
try:
    fd = os.pidfd_open(pid)
    # Read after the pidfd is open: if PID is another process by now, the signal below finds the old one gone.
    real = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
    with open(f"/proc/{pid}/stat") as stat:
        ppid = stat.read().rsplit(")", 1)[1].split()[1]
    with open(f"/proc/{pid}/environ", "rb") as environ:
        ours = f"ATM_CORE_HOME={home}".encode() in environ.read().split(b"\0")
except OSError:
    sys.exit(0)
if real == exe and (ppid == parent or ours):
    try:
        signal.pidfd_send_signal(fd, signal.SIGTERM)
    except ProcessLookupError:
        pass
PY
}

demo_tmux_conf() {
  cp "$DEMO_TMUX_CONF" "$1"
  # Read once by the demo's tmux, on a throwaway server of its own beside CONF, with no config and no session, so
  # no pane and no shell: source-file reports every error. The server ends with the command.
  local check errors status=0
  check=$(dirname "$1")/tmux-check.sock
  errors=$(env -i PATH="$DEMO_PATH" SHELL=/bin/sh TERM=xterm-256color tmux -S "$check" -f /dev/null start-server \; \
    source-file "$1" 2>&1) || status=$?
  rm -f "$check"
  if [ "$status" -ne 0 ] || [ -n "$errors" ]; then
    echo "demo: this tmux ($(env -i PATH="$DEMO_PATH" tmux -V)) finds errors in $DEMO_TMUX_CONF:" >&2
    echo "$errors" >&2
    return 1
  fi
}

demo_tmux() {
  local socket=$1 conf=$2 bin=$3
  shift 3
  env -i HOME="$HOME" USER="${USER:-}" LOGNAME="${LOGNAME:-${USER:-}}" LANG="${LANG:-C.UTF-8}" \
    ${LC_ALL:+LC_ALL="$LC_ALL"} ${COLORTERM:+COLORTERM="$COLORTERM"} TERM="${TERM:-xterm-256color}" \
    ${WAYLAND_DISPLAY:+WAYLAND_DISPLAY="$WAYLAND_DISPLAY"} ${XDG_RUNTIME_DIR:+XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR"} \
    ${DISPLAY:+DISPLAY="$DISPLAY"} \
    PATH="$bin:$DEMO_PATH" ATM_CORE_HOME="$ATM_CORE_HOME" SHELL=/bin/sh \
    tmux -S "$socket" -f "$conf" "$@"
}
