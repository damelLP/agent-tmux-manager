#!/usr/bin/env bash
# Try `atm chat` on REAL agents: run this in a terminal of its own (inside tmux or not).
#   scripts/chat-live.sh
# Starts this build's atmd on a temp ATM_CORE_HOME, three agents in their boxes on the cheapest models (two claude
# haiku, one pi luna), each with a small task so there is something to watch, and `atm chat` on a private tmux
# server, then attaches. The server is on a socket in the temp folder, runs none of the owner's tmux config, hooks
# or keys (scripts/demo-tmux.sh: his look is kept, his keys that run the live atm are not), and gives its panes a
# clean environment with this build's atm first on PATH. On detach, or when the last pane closes, it stops the
# agents, atmd and the tmux server and removes both temp folders; if it cannot stop them all, it keeps both and
# says how to finish by hand. It never touches the live ATM: see
# chat-demo.sh, whose guard (diagnostics, run every second) this shares.
#
# The agents' tasks (model turns are spent, roughly 2-4 US cents a run on haiku and luna):
#   fizz (claude haiku)  writes fizz.py, runs it, and reports the last line;
#   ask  (claude haiku)  asks you with a blocker which greeting to write, waits for your answer, then writes it;
#   tidy (pi luna)       reads the folder's README.md and main.rs and suggests one change.
# Each works in a small git repo with an uncommitted change: press `w` and pick `diff` to see it (atm-chat-diff).
# Window 0 shows how to reach this atmd by hand. prefix-a jumps to the agents pane.
#
# ATM_CHAT_LIVE_ATTACH=0: do not attach; print the tmux server's socket and wait until it ends (for scripted checks).
# The agents' folders are under $HOME (a box may not be granted a folder in /tmp); atmd's state is in /tmp, where
# its socket path stays short.
set -euo pipefail
unset ATM_SOCKET ATM_AGENT

cd "$(dirname "$0")/.."
. scripts/demo-tmux.sh
demo_scrub_git
cargo build -q -p atm -p atmd
ATM=$PWD/target/debug/atm
ATMD=$PWD/target/debug/atmd
DIFF=$PWD/scripts/atm-chat-diff

ATM_CORE_HOME=$(mktemp -d)
ATM_CORE_HOME=$(cd "$ATM_CORE_HOME" && pwd -P)
export ATM_CORE_HOME
WORK=$(mktemp -d "$HOME/atm-chat-live.XXXXXX")
WORK=$(cd "$WORK" && pwd -P)
BIN=$ATM_CORE_HOME/bin
# Fresh, so any tmux server on it is this run's.
SOCK=$ATM_CORE_HOME/tmux.sock
CONF=$ATM_CORE_HOME/tmux.conf
ATMD_PID=
GUARD_PID=
# How anything is run here: this build's atm first on a PATH with nothing of the owner's.
RUN="env -u ATM_SOCKET ATM_CORE_HOME=$ATM_CORE_HOME PATH=$BIN:/usr/local/bin:/usr/bin:/bin"
T() { demo_tmux "$SOCK" "$CONF" "$BIN" "$@"; }

# atmd and so the agents see ATM_SOCKET only as a path nothing listens on: the owner's claude hooks, should any
# reach a box, find no live ATM (as scripts/acceptance-*.sh run it). PATH is the owner's: it finds claude and pi.
start_atmd() {
  env ATM_SOCKET=/nonexistent ATM_CORE_HOME="$ATM_CORE_HOME" PATH="$BIN:$PATH" "$ATMD" 2>>"$ATM_CORE_HOME/atmd.err" &
  ATMD_PID=$!
  for _ in $(seq 100); do
    $RUN "$ATM" list >/dev/null 2>&1 && return 0
    kill -0 "$ATMD_PID" 2>/dev/null || return 1
    sleep 0.1
  done
  return 1
}

cleanup() {
  set +e
  local kept=
  [ -n "$GUARD_PID" ] && demo_kill "$GUARD_PID" "$BASH"
  [ -S "$SOCK" ] && T kill-server 2>/dev/null
  if [ -n "$ATMD_PID" ]; then
    # Every agent, also those started by hand in the demo, through an atmd brought back if it is gone: agents
    # outlive their atmd. Then every atmd of this build on this state folder, also one restarted by hand.
    $RUN "$ATM" list >/dev/null 2>&1 || start_atmd || kept="atmd did not come back to stop the agents"
    # An empty list is no agents only if listing worked (pipefail: atm and jq both).
    local ids
    if ids=$($RUN "$ATM" list --json 2>/dev/null | jq -r '.id // empty'); then
      for id in $ids; do
        $RUN "$ATM" stop "$id" >/dev/null 2>&1 || kept="atm stop $id failed"
      done
    else
      kept="the agents could not be listed"
    fi
    demo_kill "$ATMD_PID" "$ATMD"
    wait "$ATMD_PID" 2>/dev/null
    for pid in $(pgrep -x atmd); do demo_kill "$pid" "$ATMD"; done
  fi
  [ -s "$ATM_CORE_HOME/guard.log" ] && cat "$ATM_CORE_HOME/guard.log" >&2
  if [ -n "$kept" ]; then
    # What could still stop them: the agents' records and the work folders.
    echo "chat-live: $kept; kept $ATM_CORE_HOME and $WORK. To finish by hand:" >&2
    echo "  $RUN $ATMD &   # if no atmd runs on it" >&2
    echo "  $RUN $ATM list; $RUN $ATM stop ID" >&2
    echo "  rm -rf $ATM_CORE_HOME $WORK" >&2
    return
  fi
  rm -rf "$ATM_CORE_HOME" "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
refuse() { echo "chat-live: refused: $*" >&2; exit 1; }

mkdir -p "$BIN"
ln -s "$ATM" "$BIN/atm"
ln -s "$DIFF" "$BIN/atm-chat-diff"
demo_tmux_conf "$CONF"

start_atmd || { cat "$ATM_CORE_HOME/atmd.err" >&2; refuse "atmd did not come up"; }

# Each agent's folder is a small repo with an uncommitted change of its own, made with no git config but this, so
# the owner's (signing, hooks) plays no part.
for id in fizz ask tidy; do
  dir=$WORK/$id
  mkdir -p "$dir"
  G() {
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$dir" -c user.name=chat-live \
      -c user.email=chat-live@example.invalid -c init.defaultBranch=main -c commit.gpgsign=false "$@"
  }
  G init -q
  printf '# %s\n\nA scratch folder for the atm chat live demo.\n' "$id" >"$dir/README.md"
  printf 'fn main() {\n    println!("hello from %s");\n}\n' "$id" >"$dir/main.rs"
  G add -A
  G commit -qm "start"
  printf 'fn main() {\n    let who = "%s";\n    println!("hello from {who}");\n}\n' "$id" >"$dir/main.rs"
done

start() {
  local id=$1
  shift
  $RUN "$ATM" start "$id" --dir "$WORK/$id" "$@" >/dev/null || refuse "atm start $id failed"
}
start fizz --model haiku -- --no-session-persistence
start ask --model haiku -- --no-session-persistence
start tidy --harness pi --model openai-codex/gpt-5.6-luna -- --no-session --no-extensions

# Keep atmd's log in its own window, even after chat quits.
cat >"$ATM_CORE_HOME/first-window" <<SCRIPT
#!/bin/sh
echo 'Real agents on a private atmd. To reach it by hand (the atm on PATH outside this server is the live one):'
echo '  $RUN $ATM list'
echo '  $RUN $ATM send fizz hello'
echo
exec tail -f "$ATM_CORE_HOME/atmd.err"
SCRIPT
chmod +x "$ATM_CORE_HOME/first-window"

T new-session -d -s live -n atmd -x "$(tput cols 2>/dev/null || echo 200)" -y "$(tput lines 2>/dev/null || echo 50)" \
  "$RUN $ATM_CORE_HOME/first-window"

# Check 1: a pane started the way atm chat starts its panes sees no live socket, this state folder and this bin
# first on PATH.
T new-window -d -n probe "$RUN /usr/bin/env >'$ATM_CORE_HOME/probe.env'"
for _ in $(seq 50); do [ -s "$ATM_CORE_HOME/probe.env" ] && break; sleep 0.1; done
[ -s "$ATM_CORE_HOME/probe.env" ] || refuse "the probe pane did not run"
grep -q '^ATM_SOCKET=' "$ATM_CORE_HOME/probe.env" && refuse "a pane would see ATM_SOCKET (the live ATM)"
grep -qx "ATM_CORE_HOME=$ATM_CORE_HOME" "$ATM_CORE_HOME/probe.env" || refuse "a pane would not use $ATM_CORE_HOME"
grep -q "^PATH=$BIN:" "$ATM_CORE_HOME/probe.env" || refuse "a pane would not find this build's atm first on PATH"

# prefix-a jumps to this window's agents pane. On this server only: atm chat never binds keys.
T bind-key -T prefix a run-shell -C "select-pane -t '#{P:#{?#{==:#{@atm-part},agents},#{pane_id},}}'"
T set-option -g status-interval 2
T set-option -g status-right "#($RUN $ATM status) %H:%M"
T new-window -n atm "$RUN '$ATM' chat"

# The guard, as chat-demo.sh's.
walk() {
  local pid=$1 under=$2 args=()
  mapfile -d '' args 2>/dev/null <"/proc/$pid/cmdline" || return 0
  case "${args[0]:-} ${args[1]:-}" in "$BIN"/atm-chat-* | *" $BIN"/atm-chat-*) under=1 ;; esac
  echo "$pid $under"
  local child
  for child in $(pgrep -P "$pid" || true); do walk "$child" "$under"; done
}
bare_atm() {
  local dir dirs=()
  IFS=: read -ra dirs <<<"$1"
  for dir in "${dirs[@]}"; do
    [ -x "${dir:-.}/atm" ] && { echo "${dir:-.}"; return; }
  done
}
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

(
  while sleep 1; do
    if ! why=$(check); then
      echo "chat-live: stopped: $why" >"$ATM_CORE_HOME/guard.log"
      T kill-server 2>/dev/null
      exit 1
    fi
  done
) &
GUARD_PID=$!

# The tasks, once the chat is up to show them.
$RUN "$ATM" send fizz 'Write fizz.py in your folder: it prints FizzBuzz for 1 to 30, one per line. Run it with python3, then reply with its last line.' >/dev/null
$RUN "$ATM" send ask "Ask @$(id -un) with a blocker (atm send --blocker) which greeting to put in greeting.txt, wait for the answer, write it to greeting.txt in your folder, then reply done." >/dev/null
$RUN "$ATM" send tidy 'Read README.md and main.rs in your folder, run git diff, and suggest one small improvement in two sentences.' >/dev/null

if [ "${ATM_CHAT_LIVE_ATTACH:-1}" = 0 ]; then
  echo "chat-live: tmux -S $SOCK; ATM_CORE_HOME=$ATM_CORE_HOME; WORK=$WORK"
  while T has-session 2>/dev/null; do sleep 1; done
else
  T attach -t live:atm
fi
