#!/usr/bin/env bash
# Try `atm chat` against the stand-in daemon: run this in a terminal of its own (inside tmux or not).
#   scripts/chat-demo.sh
# Starts atm-standin on a temp ATM_CORE_HOME and a private tmux server, runs `atm chat` there and attaches. The
# server is on a socket in the temp folder and runs none of the owner's tmux config, hooks or keys
# (scripts/demo-tmux.sh: his look is kept, his keys that run the live atm are not). On detach, or when the last
# pane closes, it stops the tmux server and the stand-in and removes the temp folder. It never touches the live ATM.
#
# Each stand-in agent works in a small git repo with an uncommitted change, and the demo's PATH has the design's
# example pane, atm-chat-diff: press `w` in a part and pick `diff` to open it.
#
# The server's environment is clean and its panes run through /bin/sh with no startup file, so the owner's shell
# startup (which puts the live ATM first on PATH and exports the live ATM_SOCKET) never runs there. Everything here
# runs as `env -u ATM_SOCKET ATM_CORE_HOME=<temp> PATH=<temp>/bin:/usr/local/bin:/usr/bin:/bin`, where <temp>/bin
# holds `atm` (a link to this build) and atm-chat-diff, and atm chat starts its panes the same way.
# The demo refuses to start unless (1) a probe pane started that way sees no ATM_SOCKET, the temp ATM_CORE_HOME
# and <temp>/bin first on PATH, and (2) the three parts are up and pass the guard. The guard then runs every
# second until the end: every atm process in this tmux server must be this build, and it and every pane program
# (atm-chat-NAME) with all it runs must have no ATM_SOCKET, the temp ATM_CORE_HOME, and a PATH on which a bare
# `atm` is <temp>/bin/atm, this build. (Not "<temp>/bin first": git puts its own folder first for what it runs.)
# If not, it stops the demo and says why. The guard is diagnostics: the isolation is the server's.
#
# Window 0 shows the stand-in's log and how to reach it by hand. prefix-a jumps to the agents pane.
# ATM_CHAT_DEMO_CONFIG, when set, names a file to copy to config.toml in the demo's temp state folder.
# This lets Space in the talk pane dictate without the demo reading the live state folder on its own.
# ATM_CHAT_DEMO_ATTACH=0: do not attach; print the tmux server's socket and wait until it ends (for scripted checks).
# Speeds: ATM_STANDIN_BEAT_MS (between two steps, default 1800), ATM_STANDIN_HOLD_MS (default 120000).
set -euo pipefail
unset ATM_SOCKET ATM_AGENT
DEMO_CONFIG=${ATM_CHAT_DEMO_CONFIG:-}
if [[ -n "$DEMO_CONFIG" && "$DEMO_CONFIG" != /* ]]; then
  DEMO_CONFIG=$PWD/$DEMO_CONFIG
fi

cd "$(dirname "$0")/.."
. scripts/demo-tmux.sh
demo_scrub_git
cargo build -q -p atm -p atm-standin
ATM=$PWD/target/debug/atm
STANDIN=$PWD/target/debug/atm-standin
DIFF=$PWD/scripts/atm-chat-diff

ATM_CORE_HOME=$(mktemp -d)
export ATM_CORE_HOME
BIN=$ATM_CORE_HOME/bin
# Fresh, so any tmux server on it is this run's.
SOCK=$ATM_CORE_HOME/tmux.sock
CONF=$ATM_CORE_HOME/tmux.conf
STANDIN_PID=
GUARD_PID=
# How anything is run in the demo: this build's atm first on a PATH with nothing of the owner's.
RUN="env -u ATM_SOCKET ATM_CORE_HOME=$ATM_CORE_HOME PATH=$BIN:/usr/local/bin:/usr/bin:/bin"
T() { demo_tmux "$SOCK" "$CONF" "$BIN" "$@"; }

cleanup() {
  [ -n "$GUARD_PID" ] && demo_kill "$GUARD_PID" "$BASH"
  [ -S "$SOCK" ] && T kill-server 2>/dev/null || true
  if [ -n "$STANDIN_PID" ]; then
    demo_kill "$STANDIN_PID" "$STANDIN"
    wait "$STANDIN_PID" 2>/dev/null || true
  fi
  [ -s "$ATM_CORE_HOME/guard.log" ] && cat "$ATM_CORE_HOME/guard.log" >&2
  rm -rf "$ATM_CORE_HOME"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
refuse() { echo "chat-demo: refused: $*" >&2; exit 1; }

if [ -n "$DEMO_CONFIG" ]; then
  [ -f "$DEMO_CONFIG" ] || refuse "ATM_CHAT_DEMO_CONFIG does not name a file"
  (umask 077; cp -- "$DEMO_CONFIG" "$ATM_CORE_HOME/config.toml") || refuse "cannot copy ATM_CHAT_DEMO_CONFIG"
fi

mkdir -p "$BIN"
ln -s "$ATM" "$BIN/atm"
ln -s "$DIFF" "$BIN/atm-chat-diff"
demo_tmux_conf "$CONF"

$RUN "$STANDIN" 2>"$ATM_CORE_HOME/standin.log" &
STANDIN_PID=$!
for _ in $(seq 100); do
  $RUN "$ATM" status >/dev/null 2>&1 && break
  kill -0 "$STANDIN_PID" 2>/dev/null || { cat "$ATM_CORE_HOME/standin.log" >&2; exit 1; }
  sleep 0.1
done
$RUN "$ATM" status >/dev/null || refuse "the stand-in did not come up"

# Each agent's folder (<temp>/work/ID, as the stand-in says) is a small repo with an uncommitted change of its own.
# Made with no git config but this, so the owner's (signing, hooks) plays no part.
for id in $($RUN "$ATM" status --json | jq -r '.agents[].id'); do
  dir=$ATM_CORE_HOME/work/$id
  mkdir -p "$dir"
  G() {
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$dir" -c user.name=stand-in \
      -c user.email=stand-in@example.invalid -c init.defaultBranch=main -c commit.gpgsign=false "$@"
  }
  G init -q
  printf '# %s\n\nWhat %s is working on.\n' "$id" "$id" >"$dir/README.md"
  printf 'fn main() {\n    println!("hello from %s");\n}\n' "$id" >"$dir/main.rs"
  G add -A
  G commit -qm "start"
  printf 'fn main() {\n    println!("hello from %s");\n    println!("%s was here");\n}\n' "$id" "$id" >"$dir/main.rs"
  for n in $(seq "${#id}"); do echo "- note $n from $id"; done >>"$dir/README.md"
done

# Keep the stand-in's log in its own window, even after chat quits.
cat >"$ATM_CORE_HOME/first-window" <<SCRIPT
#!/bin/sh
echo 'To reach the stand-in by hand (the atm on PATH is the live one):'
echo '  $RUN $ATM status'
echo '  $RUN $ATM send pi-1 hello'
echo
exec tail -f "$ATM_CORE_HOME/standin.log"
SCRIPT
chmod +x "$ATM_CORE_HOME/first-window"

T new-session -d -s demo -n standin -x "$(tput cols 2>/dev/null || echo 200)" -y "$(tput lines 2>/dev/null || echo 50)" \
  "$RUN $ATM_CORE_HOME/first-window"

# Check 1: a pane started the way atm chat starts its panes sees no live socket, the demo's state folder and the
# demo's bin first on PATH.
T new-window -d -n probe "$RUN /usr/bin/env >'$ATM_CORE_HOME/probe.env'"
for _ in $(seq 50); do [ -s "$ATM_CORE_HOME/probe.env" ] && break; sleep 0.1; done
[ -s "$ATM_CORE_HOME/probe.env" ] || refuse "the probe pane did not run"
grep -q '^ATM_SOCKET=' "$ATM_CORE_HOME/probe.env" && refuse "a pane would see ATM_SOCKET (the live ATM)"
grep -qx "ATM_CORE_HOME=$ATM_CORE_HOME" "$ATM_CORE_HOME/probe.env" || refuse "a pane would not use $ATM_CORE_HOME"
grep -q "^PATH=$BIN:" "$ATM_CORE_HOME/probe.env" || refuse "a pane would not find this build's atm first on PATH"

# prefix-a jumps to this window's agents pane, as the owner's own prefix-a jumps to the live ATM's sidebar. On this
# server only: atm chat never binds keys. For his own server it is one line of his tmux config, his to add.
T bind-key -T prefix a run-shell -C "select-pane -t '#{P:#{?#{==:#{@atm-part},agents},#{pane_id},}}'"

# Ctrl-click opens the web link under the mouse, on this server only, for the same reason. The chat marks a link's
# cells with where they go; tmux has the mouse, and this is the line that opens it. #{q:} quotes the address for
# the shell. Only http and https links are opened; any other Ctrl-click goes to the pane as before. Without the
# redirect and `|| true`, an opener that prints or fails would put the pane into tmux's view mode.
T bind-key -n C-MouseDown1Pane if-shell -F '#{m/r:^https?://,#{mouse_hyperlink}}' \
  'run-shell -b "xdg-open #{q:mouse_hyperlink} >/dev/null 2>&1 || true"' 'send-keys -M'

# The line the owner can add to his own status bar, shown here on this server only.
T set-option -g status-interval 2
T set-option -g status-right "#($RUN $ATM status) %H:%M"
T new-window -n atm "$RUN '$ATM' chat"

# Every process under this server's panes, with 1 when it is a pane program (atm-chat-NAME) or runs under one.
walk() {
  local pid=$1 under=$2 args=()
  mapfile -d '' args 2>/dev/null <"/proc/$pid/cmdline" || return 0
  case "${args[0]:-} ${args[1]:-}" in "$BIN"/atm-chat-* | *" $BIN"/atm-chat-*) under=1 ;; esac
  echo "$pid $under"
  local child
  for child in $(pgrep -P "$pid" || true); do walk "$child" "$under"; done
}
# The folder a bare `atm` comes from on the PATH in $1, or nothing.
bare_atm() {
  local dir dirs=()
  IFS=: read -ra dirs <<<"$1"
  for dir in "${dirs[@]}"; do
    [ -x "${dir:-.}/atm" ] && { echo "${dir:-.}"; return; }
  done
}
# The guard: prints why and fails when a process breaks the rule in the header; sets ATMS to the atm count.
check() {
  local pid under exe env pane from
  ATMS=0
  for pane in $(T list-panes -a -F '#{pane_pid}' 2>/dev/null); do
    while read -r pid under; do
      exe=$(readlink "/proc/$pid/exe" 2>/dev/null) || continue
      case $exe in
        */atm | */atm\ \(deleted\))
          [ "$exe" = "$ATM" ] || { echo "process $pid runs $exe, not this build"; return 1; }
          ATMS=$((ATMS + 1)) ;;
        *) [ "$under" = 1 ] || continue ;;
      esac
      env=$(tr '\0' '\n' <"/proc/$pid/environ" 2>/dev/null) || continue
      if grep -q '^ATM_SOCKET=' <<<"$env"; then echo "process $pid ($exe) sees ATM_SOCKET (the live ATM)"; return 1; fi
      grep -qx "ATM_CORE_HOME=$ATM_CORE_HOME" <<<"$env" || { echo "process $pid ($exe) is not on $ATM_CORE_HOME"; return 1; }
      from=$(bare_atm "$(sed -n 's/^PATH=//p' <<<"$env")")
      [ "$from" = "$BIN" ] || { echo "process $pid ($exe): a bare atm there is ${from:-none}/atm, not $BIN/atm"; return 1; }
    done < <(walk "$pane" 0)
  done
}

# Check 2: the three parts are up and pass the guard.
for _ in $(seq 100); do
  [ "$(T list-panes -a -F '#{@atm-part}' | grep -c .)" -ge 3 ] && break
  sleep 0.1
done
[ "$(T list-panes -a -F '#{@atm-part}' | grep -c .)" -ge 3 ] || refuse "atm chat did not open its three parts"
check >"$ATM_CORE_HOME/why" || refuse "$(cat "$ATM_CORE_HOME/why")"
[ "$ATMS" -ge 3 ] || refuse "found $ATMS atm processes to check, expected the three parts"

# The guard, until the end: on a breach it stops this server, which ends the demo, and says why on the way out.
(
  while sleep 1; do
    if ! why=$(check); then
      echo "chat-demo: stopped: $why" >"$ATM_CORE_HOME/guard.log"
      T kill-server 2>/dev/null
      exit 1
    fi
  done
) &
GUARD_PID=$!

if [ "${ATM_CHAT_DEMO_ATTACH:-1}" = 0 ]; then
  echo "chat-demo: tmux -S $SOCK; ATM_CORE_HOME=$ATM_CORE_HOME"
  while T has-session 2>/dev/null; do sleep 1; done
else
  T attach -t demo:atm
fi
