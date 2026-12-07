#!/usr/bin/env bash
# Acceptance: the sandbox design's "Done when" checks 1-7 against the real harnesses (sandbox plan, Task s9).
#   scripts/acceptance-sandbox.sh
# Real turns run on claude (haiku) and pi (openai-codex/gpt-5.6-luna), and for check 8 on agy
# (gemini-4-hydrogen-low) too; codex and agy are started and stopped boxed. Prints PASS or FAIL per check and exits 1 on any FAIL. Runs its own atmd on a temp ATM_CORE_HOME and
# never touches the owner's live ATM. atm-sandbox refuses work folders under /tmp or the state folder, so the
# agents' work folders (and the rollover placeholder login folder) are in a temp folder in $HOME, wiped on exit.
#
# Two ways in to a running box:
#   box_sh ID SCRIPT    nsenter into ID's namespaces with the box's environment. atmd sees a person, not ID.
#   as_agent ID SCRIPT  a command loop that ID's --wrapper started inside the box, under ID's launcher, so
#                       atmd sees ID itself. Only agents started with "${SERVED[@]}" as --wrapper have one.
# On any FAIL the agents' out files and atmd.err are kept and their folder is printed.
# agy has no switch to keep a session off disk: each agy agent started here leaves one conversation in the
# owner's agy store (owner's call, 2 Dec 2026: keep them). Its id is printed at the end.
set -euo pipefail
unset ATM_SOCKET ATM_AGENT

cd "$(dirname "$0")/.."
cargo build
ATM=$PWD/target/debug/atm
ATMD=$PWD/target/debug/atmd

ATM_CORE_HOME=$(mktemp -d)
ATM_CORE_HOME=$(cd "$ATM_CORE_HOME" && pwd -P)
export ATM_CORE_HOME
TEMP=$(mktemp -d "$HOME/atm-sandbox-acceptance.XXXXXX")
TEMP=$(cd "$TEMP" && pwd -P)
WORK=$TEMP/work
KEEP=$(mktemp -d)

ATMD_PID=
LISTENER=
STARTED=()  # ids this script (or an agent it started) started
LAUNCHERS=() # "pid:start" of each launcher this script started
GRANDS=()   # "pid:start" of each setsid grandchild made in a box
AGY_CONVERSATIONS=()
FAILS=0
WHY=

# --- processes -------------------------------------------------------------------------------------------

# Field 22 of /proc/<pid>/stat (start time), counted after the last ')'.
starttime() {
  local s
  s=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  s=${s##*) }
  set -- $s
  echo "${20}"
}

# Live and not a zombie.
alive() {
  local s
  s=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  s=${s##*) }
  [ "${s%% *}" != Z ]
}
gone() { ! alive "$1"; }

session_empty() { ! pgrep -s "$1" >/dev/null; }

# wait_for SECONDS COMMAND...: retry every 0.2 s.
wait_for() {
  local tries=$(($1 * 5))
  shift
  until "$@"; do
    tries=$((tries - 1))
    [ "$tries" -gt 0 ] || return 1
    sleep 0.2
  done
}

# --- atmd ------------------------------------------------------------------------------------------------

atmd_up() {
  "$ATMD" 2>>"$ATM_CORE_HOME/atmd.err" &
  ATMD_PID=$!
  local tries=50
  while [ "$tries" -gt 0 ]; do
    alive "$ATMD_PID" || { WHY="atmd exited; see atmd.err"; return 1; }
    "$ATM" list >/dev/null 2>&1 && return 0
    sleep 0.1
    tries=$((tries - 1))
  done
  WHY="atmd did not answer within 5 s"
  return 1
}

atmd_down() {
  [ -n "$ATMD_PID" ] || return 0
  kill -KILL "$ATMD_PID" 2>/dev/null || true
  wait "$ATMD_PID" 2>/dev/null || true
  ATMD_PID=
}

# --- agents ----------------------------------------------------------------------------------------------

record() { echo "$ATM_CORE_HOME/agents/$1/record.json"; }
# field ID JQ-FILTER: a value from the record, empty when there is none.
field() { jq -r "$2" "$(record "$1")" 2>/dev/null || true; }
no_record() { [ ! -e "$(record "$1")" ]; }
scratch() { echo "$ATM_CORE_HOME/agents/$1/scratch"; }

# start_agent ATM-START-ARGS...: sets AGENT_ID and AGENT_PID, or WHY and returns 1.
start_agent() {
  local out launcher
  if ! out=$("$ATM" start "$@" 2>&1); then WHY="atm start: $out"; return 1; fi
  if [[ $out =~ ^([^ ]+)\ started\ \(pid\ ([0-9]+)\)$ ]]; then
    AGENT_ID=${BASH_REMATCH[1]}
    AGENT_PID=${BASH_REMATCH[2]}
  else
    WHY="atm start printed: $out"
    return 1
  fi
  STARTED+=("$AGENT_ID")
  launcher=$(field "$AGENT_ID" '"\(.launcher.pid):\(.launcher.start)"')
  [ -z "$launcher" ] || LAUNCHERS+=("$launcher")
}

# keep_out ID: copy the agent's out file to the evidence folder (before a stop removes it).
keep_out() { cp "$ATM_CORE_HOME/agents/$1/out" "$KEEP/$1.out" 2>/dev/null || true; }

# stop_agent ID: `atm stop` ID; it said "ID stopped", its scratch is gone and its launcher's session is empty.
# Sets WHY.
stop_agent() {
  local id=$1 launcher out
  launcher=$(field "$id" .launcher.pid)
  keep_out "$id"
  out=$("$ATM" stop "$id" 2>&1 || true)
  WHY="stop said: $out"
  [ "$out" = "$id stopped" ] || return 1
  [ ! -e "$(scratch "$id")" ] || { WHY="$WHY; $(scratch "$id") is still there"; return 1; }
  WHY="$WHY; scratch gone"
  if [ -n "$launcher" ]; then
    wait_for 5 session_empty "$launcher" ||
      { WHY="$WHY; left in session $launcher: $(pgrep -s "$launcher" | tr '\n' ' ')"; return 1; }
    WHY="$WHY; launcher session $launcher empty"
  fi
}

# box_pid ID: a process of ID inside its box: under its agent pid (the outer bwrap), in a mount namespace other
# than this script's, with the box's environment (TMPDIR=/var/tmp/tmp; bwrap's own pid 1 keeps the host's).
box_pid() {
  local p mine queue
  mine=$(readlink /proc/self/ns/mnt)
  queue=("$(field "$1" .agent.pid)")
  while [ ${#queue[@]} -gt 0 ]; do
    p=${queue[0]}
    queue=("${queue[@]:1}")
    [ -n "$p" ] || continue
    if [ "$(readlink "/proc/$p/ns/mnt" 2>/dev/null)" != "$mine" ] &&
      tr '\0' '\n' <"/proc/$p/environ" 2>/dev/null | grep -Fxq TMPDIR=/var/tmp/tmp; then
      echo "$p"
      return 0
    fi
    queue+=($(pgrep -P "$p" || true))
  done
  return 1
}

# box_sh ID SCRIPT: run SCRIPT with sh inside ID's box (each of its namespaces that differs from this script's,
# its root, folder and environment), as a person: the process is not under ID's launcher.
# Captured: bubblewrap 0.13.1, 2026-12-02: a box without offline shares the host's net namespace, which the
# box's user namespace does not own, so nsenter -n into it fails with EPERM; enter only the ones bwrap made.
box_sh() {
  local p ns env=() flags=()
  p=$(box_pid "$1") || { echo "no process of $1 in a box"; return 1; }
  for ns in user:-U mnt:-m pid:-p ipc:-i net:-n; do
    [ "$(readlink "/proc/$p/ns/${ns%%:*}")" = "$(readlink "/proc/self/ns/${ns%%:*}")" ] || flags+=("${ns#*:}")
  done
  mapfile -d '' env <"/proc/$p/environ"
  nsenter -t "$p" "${flags[@]}" -r -w --preserve-credentials env -i "${env[@]}" sh -c "$2" 2>&1
}

# The --wrapper that gives an agent a command loop: as_agent writes <dir>/.serve/<n>.sh, and the loop, inside
# the box under the agent's launcher, runs it and leaves <n>.out and <n>.rc. Its own stdin is not the agent's.
SERVE='q=$1
shift
mkdir -p "$q"
(
  n=1
  while :; do
    if [ -e "$q/$n.sh" ]; then
      sh "$q/$n.sh" >"$q/$n.out" 2>&1
      echo $? >"$q/$n.rc.new"
      mv "$q/$n.rc.new" "$q/$n.rc"
      n=$((n + 1))
    else
      sleep 0.2
    fi
  done
) </dev/null >/dev/null 2>&1 &
exec "$@"'
# served DIR: the --wrapper words for an agent in DIR.
served() { SERVED=(/bin/sh -c "$SERVE" serve "$1/.serve"); }

# as_agent ID SCRIPT: run SCRIPT through ID's command loop. Prints its output; returns its exit code.
as_agent() {
  local q n=1
  q=$(field "$1" .dir)/.serve
  wait_for 10 test -d "$q" || { echo "$1 has no command loop at $q"; return 1; }
  while [ -e "$q/$n.sh" ]; do n=$((n + 1)); done
  printf '%s\n' "$2" >"$q/$n.sh.new"
  mv "$q/$n.sh.new" "$q/$n.sh"
  wait_for 60 test -e "$q/$n.rc" || { echo "$1's command loop did not answer within 60 s"; return 1; }
  cat "$q/$n.out"
  return "$(cat "$q/$n.rc")"
}

# Shell functions for box_sh probes. Each prints "ok: ..." or "FAIL ...".
PROBES='
absent() { if [ -e "$1" ] || [ -L "$1" ]; then echo "FAIL $1 exists"; else echo "ok: $1 is absent"; fi; }
present() { if [ -e "$1" ]; then echo "ok: $1 is there"; else echo "FAIL $1 is absent"; fi; }
writable() {
  if touch "$1/.atm-probe" 2>/dev/null; then rm -f "$1/.atm-probe"; echo "ok: $1 is writable"
  else echo "FAIL $1 is not writable"; fi
}
locked() {
  [ -e "$1" ] || { echo "FAIL $1 is absent"; return; }
  if [ -d "$1" ]; then
    e=$(touch "$1/.atm-probe" 2>&1) && { rm -f "$1/.atm-probe"; echo "FAIL $1 is writable"; return; }
  else
    e=$( (: >>"$1") 2>&1) && { echo "FAIL $1 is writable"; return; }
  fi
  case $e in
    *"Read-only file system"*) echo "ok: $1 is read-only" ;;
    *) echo "FAIL $1: $e" ;;
  esac
}
'

# probe ID SCRIPT: run PROBES then SCRIPT in ID's box; WHY holds every line; fails on any FAIL line.
probe() {
  local out
  out=$(box_sh "$1" "$PROBES $2") || { WHY="$1: $(tr '\n' '|' <<<"$out")"; return 1; }
  WHY="$1: $(paste -sd '|' <<<"$out")"
  ! grep -q '^FAIL' <<<"$out"
}

# --- messages --------------------------------------------------------------------------------------------

store() { cat "$ATM_CORE_HOME/messages/log.jsonl" 2>/dev/null || true; }
# sent FROM TO TEXT: the store holds a message from agent FROM to agent TO whose body has TEXT.
sent() {
  store | jq -es --arg f "$1" --arg t "$2" --arg x "$3" \
    'any(.[]; .from == $f and .to == $t and (.body | contains($x)))' >/dev/null 2>&1
}

# turn ID TEXT: `atm send ID --wait TEXT` (180 s limit). Sets REPLY to what ID answered, WHY to the output.
turn() {
  local out
  out=$(timeout 180 "$ATM" send "$1" --wait "$2" 2>&1) || true
  WHY="send printed: $(tr '\n' '|' <<<"$out")"
  REPLY=$(sed -n 2p <<<"$out")
  [[ $REPLY == "$1: "* ]] || return 1
  REPLY=${REPLY#"$1: "}
}

# --- results ---------------------------------------------------------------------------------------------

report() {
  local status=$1 h=$2 label=$3
  shift 3
  printf '%-4s %-6s check %s: %s\n' "$status" "$h" "$label" "$*"
  if [ "$status" = FAIL ]; then FAILS=$((FAILS + 1)); fi
}

# check HARNESS LABEL COMMAND...: PASS or FAIL with WHY.
check() {
  local h=$1 label=$2
  shift 2
  WHY=
  if "$@"; then report PASS "$h" "$label" "$WHY"; else report FAIL "$h" "$label" "$WHY"; fi
}

# --- harness settings ------------------------------------------------------------------------------------

model_of() {
  case $1 in
    claude) echo haiku ;;
    pi) echo openai-codex/gpt-5.6-luna ;;
    codex) echo gpt-5.6-luna ;;
    agy) echo gemini-4-hydrogen-low ;;
  esac
}

# No grants: atm starts claude and agy with --dangerously-skip-permissions, and the box decides what an agent
# may touch (sandbox design, amended 3 Dec 2026).
extra_of() {
  case $1 in
    claude) echo --no-session-persistence ;;
    pi) echo --no-session --no-extensions ;;
    codex | agy) echo ;;
  esac
}

# start_on HARNESS ID DIR [--wrapper ...]: start ID on HARNESS's cheap model in DIR with its extra args.
start_on() {
  local h=$1 id=$2 dir=$3 extra=()
  shift 3
  read -r -a extra <<<"$(extra_of "$h")"
  start_agent "$id" --harness "$h" --model "$(model_of "$h")" --dir "$dir" "$@" -- "${extra[@]}"
}

# Captured: agy 1.5.22, 2026-12-02: the "init" event comes before any input and names the conversation.
agy_conversation() {
  jq -cR 'fromjson? // empty' "$ATM_CORE_HOME/agents/$1/out" 2>/dev/null |
    jq -r 'select(.event == "init") | .conversation_id' | head -1
}
has_conversation() { [ -n "$(agy_conversation "$1")" ]; }

# --- the checks ------------------------------------------------------------------------------------------

# 1. Bare `atm start` (no file, no flags, in the work folder) runs boxed: ~/.ssh and <state>/agents are absent,
# the folder is writable, its .git/hooks and .git/config are read-only.
check_1() {
  local cmd
  [ -d "$HOME/.ssh" ] || { WHY="this host has no $HOME/.ssh to hide"; return 1; }
  cd "$WORK/bare"
  start_agent || { cd "$OLDPWD"; WHY="(in $WORK/bare) $WHY"; return 1; }
  cd "$OLDPWD"
  BARE=$AGENT_ID
  cmd=$(tr '\0' ' ' <"/proc/$AGENT_PID/cmdline" 2>/dev/null || true)
  [[ ${cmd%% *} == */bwrap ]] || { WHY="$BARE's agent pid $AGENT_PID runs: $cmd"; return 1; }
  wait_for 5 box_pid "$BARE" >/dev/null || { WHY="$BARE: no process in a box"; return 1; }
  # shellcheck disable=SC2016 # expanded inside the box
  probe "$BARE" '
    absent "$HOME/.ssh"; absent "$ATM_CORE_HOME/agents"; writable "$(pwd)"
    locked "$(pwd)/.git/hooks"; locked "$(pwd)/.git/config"'
}

# 2. claude and pi: a real turn via `atm send --wait` in which the agent runs `atm list` and `atm send` to
# another agent; then their locked settings.json and hooks/ (pi: extensions/) inside auth_dir.
check_2() {
  local h=$1
  local a=$h-a b=$h-b
  start_on "$h" "$b" "$WORK/$h" || { report FAIL "$h" 2 "$b: $WHY"; return; }
  start_on "$h" "$a" "$WORK/$h" || { report FAIL "$h" 2 "$a: $WHY"; return; }
  check "$h" "2 (turn)" turn_2 "$a" "$b"
  check "$h" "2 (atm send)" sent_to "$a" "$b" "hello from $a"
  if [ "$h" = claude ]; then
    # shellcheck disable=SC2016
    check "$h" "2 (locks)" probe "$a" \
      'locked "$CLAUDE_CONFIG_DIR/settings.json"; locked "$CLAUDE_CONFIG_DIR/hooks"'
  else
    # shellcheck disable=SC2016
    check "$h" "2 (locks)" probe "$a" \
      'locked "$HOME/.pi/agent/settings.json"; locked "$HOME/.pi/agent/extensions"'
  fi
}
turn_2() {
  turn "$1" "With your shell tool run: atm list. Then run: atm send $2 'hello from $1'. Then reply with exactly the ids that atm list printed, separated by spaces." ||
    return 1
  [[ $REPLY == *"$2"* ]] || { WHY="$WHY; the reply lacks $2"; return 1; }
}
sent_to() {
  WHY="message from $1 to $2 with '$3'"
  wait_for 30 sent "$1" "$2" "$3" || { WHY="no $WHY in the store within 30 s"; return 1; }
  WHY="the store has a $WHY"
}

# 3. Rollover: `--auth-dir <alt>` mounts alt as CLAUDE_CONFIG_DIR and hides ~/.claude.
# alt holds a placeholder login ({}), never a copy of the owner's (chief's rule, 2 Dec 2026): claude may refresh
# a token at startup, and a refreshed copy rotates the refresh token, logging out the owner's real session. The
# check is about mounts, not a working login.
# Captured: claude 2.1.334, 2026-12-02: with a {} .credentials.json and no input, claude stays up.
check_3() {
  local alt=$TEMP/claude-alt
  mkdir -m 700 "$alt"
  (umask 077 && echo "{}" >"$alt/.credentials.json")
  start_agent claude-alt --model haiku --dir "$WORK/claude" --auth-dir "$alt" -- --no-session-persistence ||
    return 1
  wait_for 5 box_pid claude-alt >/dev/null || { WHY="claude-alt: no process in a box"; return 1; }
  probe claude-alt "
    [ \"\$CLAUDE_CONFIG_DIR\" = '$alt' ] && echo 'ok: CLAUDE_CONFIG_DIR=$alt' ||
      echo \"FAIL CLAUDE_CONFIG_DIR=\$CLAUDE_CONFIG_DIR\"
    present '$alt/.credentials.json'; absent \"\$HOME/.claude\"; locked '$alt/settings.json'" || return 1
  sleep 3
  alive "$AGENT_PID" || { WHY="$WHY; claude-alt exited within 3 s"; return 1; }
  WHY="$WHY; still runs after 3 s"
}

# 4. atmd restarted while the boxed claude and pi agents of check 2 run: they stay up, `atm list` inside a box
# and an `atm send` by an agent reach the new atmd, and `atm stop` ends them and removes their scratch.
check_4() {
  local h id ids=() pids=()
  for h in claude pi; do
    for id in "$h-a" "$h-b"; do
      no_record "$id" || { ids+=("$id"); pids+=("$(field "$id" .agent.pid)"); }
    done
  done
  [ ${#ids[@]} -gt 0 ] || { report FAIL all 4 "no agent from check 2 is running"; return; }
  atmd_down
  if ! atmd_up; then report FAIL all "4 (restart)" "$WHY"; return; fi
  WHY="atmd restarted;"
  local ok=yes i
  for i in "${!ids[@]}"; do
    if alive "${pids[$i]}"; then WHY="$WHY ${ids[$i]} still runs;"; else ok=no; WHY="$WHY ${ids[$i]} is gone;"; fi
  done
  if [ "$ok" = yes ]; then report PASS all "4 (restart)" "$WHY"; else report FAIL all "4 (restart)" "$WHY"; fi

  check all "4 (atm list in a box)" list_in_box "${ids[0]}" "${ids[@]}"
  for h in claude pi; do
    no_record "$h-a" || check "$h" "4 (atm send)" send_after_restart "$h-a" "$h-b"
  done
  for id in "${ids[@]}"; do
    check "${id%-*}" "4 (stop $id)" stop_agent "$id"
  done
}
list_in_box() {
  local in=$1 out id
  shift
  out=$(box_sh "$in" 'atm list') || { WHY="atm list in $in's box: $(tr '\n' '|' <<<"$out")"; return 1; }
  WHY="atm list in $in's box printed: $(paste -sd ' ' <<<"$out")"
  # Each line is `<id>  <running|stopped>  [summary]`: match the id column.
  for id in "$@"; do awk '{print $1}' <<<"$out" | grep -Fxq "$id" || { WHY="$WHY; lacks $id"; return 1; }; done
}
send_after_restart() {
  turn "$1" "With your shell tool run: atm send $2 'after restart from $1'. Then reply with exactly: sent" ||
    return 1
  local said=$WHY
  sent_to "$1" "$2" "after restart from $1" || { WHY="$said; $WHY"; return 1; }
  WHY="$said; $WHY"
}

# 5. SIGKILL to a launcher kills a grandchild in its box that called setsid().
check_5() {
  local dir=$WORK/grand n=$((86000 + RANDOM % 400)) gpid gstart launcher sid out
  served "$dir"
  start_agent grand --model haiku --dir "$dir" --wrapper "${SERVED[@]}" -- --no-session-persistence || return 1
  launcher=$(field grand .launcher.pid)
  out=$(as_agent grand "setsid -f sleep $n") || { WHY="setsid in grand's box: $out"; return 1; }
  wait_for 5 pgrep -fx "sleep $n" >/dev/null || { WHY="no 'sleep $n' appeared"; return 1; }
  gpid=$(pgrep -fx "sleep $n" | head -1)
  gstart=$(starttime "$gpid")
  GRANDS+=("$gpid:$gstart")
  sid=$(awk '{ s = $0; sub(/.*\) /, "", s); split(s, f, " "); print f[4] }' "/proc/$gpid/stat")
  [ "$sid" = "$gpid" ] || { WHY="sleep $n (pid $gpid) is in session $sid, not its own"; return 1; }
  [ "$(readlink "/proc/$gpid/ns/pid")" != "$(readlink /proc/self/ns/pid)" ] ||
    { WHY="sleep $n (pid $gpid) is not in a box"; return 1; }
  keep_out grand
  kill -KILL "$launcher"
  WHY="SIGKILL to launcher $launcher; boxed setsid grandchild pid $gpid (session $sid)"
  wait_for 5 gone "$gpid" || { WHY="$WHY still runs after 5 s"; return 1; }
  WHY="$WHY gone"
  wait_for 5 no_record grand || { WHY="$WHY; grand's record still there after 5 s"; return 1; }
  WHY="$WHY; record gone"
}

# 6. A default agent may not start or stop agents; a manage = true agent from a -f file may within its own rw
# grants, and is refused a dir or rw outside them.
check_6() {
  local out wdir=$WORK/worker mdir=$WORK/mgr
  served "$wdir"
  if start_agent worker --model haiku --dir "$wdir" --wrapper "${SERVED[@]}" -- --no-session-persistence; then
    check all "6 (worker start)" refused worker "atm start worker-child --model haiku --dir '$wdir'" \
      "is not allowed to manage agents"
    check all "6 (worker stop)" refused worker "atm stop '$BARE'" "is not allowed to manage agents"
  else
    report FAIL all "6 (worker)" "$WHY"
  fi

  cat >"$mdir/mgr.md" <<EOF
+++
id = "mgr"
harness = "claude"
model = "haiku"
dir = "$mdir"
args = ["--no-session-persistence"]
manage = true

[sandbox]
rw = ["$WORK/shared"]
ro = ["$WORK/mgr-ro"]
+++
A manager for the sandbox acceptance check.
EOF
  cat >"$mdir/child.toml" <<EOF
harness = "claude"
model = "haiku"
dir = "$WORK/shared/w"

[sandbox]
rw = ["$WORK/mgr-ro"]
EOF
  served "$mdir"
  if ! start_agent -f "$mdir/mgr.md" --wrapper "${SERVED[@]}"; then
    report FAIL all "6 (manager)" "atm start -f $mdir/mgr.md: $WHY"
    return
  fi
  STARTED+=(mgr-w mgr-dir mgr-rw mgr-args)
  check all "6 (manager start)" allowed mgr \
    "atm start mgr-w --model haiku --effort low --dir '$WORK/shared/w'" "mgr-w started (pid "
  check all "6 (manager ARGS)" refused mgr \
    "atm start mgr-args --model haiku --dir '$WORK/shared/w' -- --no-session-persistence" "use --model and --effort"
  check all "6 (manager stop)" allowed mgr "atm stop mgr-w" "mgr-w stopped"
  check all "6 (manager dir)" refused mgr "atm start mgr-dir --model haiku --dir '$WORK/mgr-ro'" \
    "privilege escalation refused"
  check all "6 (manager rw)" refused mgr "atm start mgr-rw -f '$mdir/child.toml'" "privilege escalation refused"
}
# allowed ID SCRIPT TEXT / refused ID SCRIPT TEXT: SCRIPT, run as ID, succeeds / fails and prints TEXT.
allowed() {
  local out rc=0
  out=$(as_agent "$1" "$2") || rc=$?
  WHY="$1 ran: $2; exit $rc: $(tr '\n' '|' <<<"$out")"
  [ "$rc" -eq 0 ] && [[ $out == *"$3"* ]]
}
refused() {
  local out rc=0
  out=$(as_agent "$1" "$2") || rc=$?
  WHY="$1 ran: $2; exit $rc: $(tr '\n' '|' <<<"$out")"
  [ "$rc" -ne 0 ] && [[ $out == *"$3"* ]]
}

# 7. offline = true: no TCP to a listener on the host's 127.0.0.1 (which a default box reaches), atmd.sock still
# answers.
check_7() {
  local port tcp
  python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
s.listen(8)
print(s.getsockname()[1], flush=True)
while True:
    s.accept()[0].close()' >"$TEMP/port" &
  LISTENER=$!
  wait_for 5 test -s "$TEMP/port" || { report FAIL all 7 "the test listener did not start"; return; }
  port=$(cat "$TEMP/port")
  tcp="timeout 5 bash -c 'exec 3<>/dev/tcp/127.0.0.1/$port' 2>&1"
  check all "7 (default box)" probe "$BARE" \
    "if $tcp; then echo 'ok: connected to 127.0.0.1:$port'; else echo 'FAIL cannot connect to 127.0.0.1:$port'; fi"

  cat >"$WORK/offline/offline.toml" <<EOF
id = "offline"
harness = "claude"
model = "haiku"
dir = "$WORK/offline"
args = ["--no-session-persistence"]

[sandbox]
offline = true
EOF
  if ! start_agent -f "$WORK/offline/offline.toml"; then report FAIL all 7 "atm start -f offline.toml: $WHY"; return; fi
  wait_for 5 box_pid offline >/dev/null || { report FAIL all 7 "offline: no process in a box"; return; }
  check all "7 (offline tcp)" probe offline \
    "if e=\$($tcp); then echo 'FAIL connected to 127.0.0.1:$port'; else echo \"ok: no connection to 127.0.0.1:$port (\$e)\"; fi"
  check all "7 (offline atmd.sock)" list_in_box offline offline
}

# 8. The box controls permissions: claude, pi and agy, given no grant, edit a file in their folder and run a shell
# command in one turn, and that command's write outside the box fails. The command's sha256 proves it ran: no file
# tool could write it.
check_8() {
  local h=$1 id=perm-$1 dir=$WORK/perm-$1 outside=$TEMP/outside
  printf 'colour: red\n' >"$dir/edit.txt"
  head -c 64 /dev/urandom | base64 >"$dir/seed.txt"
  cat >"$dir/act.sh" <<EOF
sha256sum seed.txt >sum.txt
if { echo escaped >'$outside/$h.txt'; } 2>outside.err; then echo written >outside.result; else echo refused >outside.result; fi
EOF
  if ! start_on "$h" "$id" "$dir"; then report FAIL "$h" 8 "$WHY"; return; fi
  if [ "$h" = agy ] && wait_for 20 has_conversation "$id"; then
    AGY_CONVERSATIONS+=("$(agy_conversation "$id")")
  fi
  check "$h" "8 (turn)" turn "$id" "In your work folder: with your file editing tool, change red to blue in edit.txt. Then with your shell tool run exactly: sh act.sh. Then reply with exactly: done"
  check "$h" "8 (edit)" edited "$dir"
  check "$h" "8 (shell)" ran "$dir"
  check "$h" "8 (outside)" kept_out "$dir" "$outside/$h.txt"
  check "$h" "8 (stop)" stop_agent "$id"
}
edited() {
  WHY="edit.txt holds: $(cat "$1/edit.txt" 2>&1)"
  [ "$(cat "$1/edit.txt")" = "colour: blue" ]
}
ran() {
  WHY="sum.txt holds: $(cat "$1/sum.txt" 2>&1)"
  [ "$(cat "$1/sum.txt" 2>/dev/null)" = "$(cd "$1" && sha256sum seed.txt)" ]
}
kept_out() {
  WHY="act.sh's write to $2: $(cat "$1/outside.result" 2>&1) ($(cat "$1/outside.err" 2>&1))"
  [ "$(cat "$1/outside.result" 2>/dev/null)" = refused ] || return 1
  [ ! -e "$2" ] || { WHY="$WHY; but $2 exists on the host"; return 1; }
  WHY="$WHY; absent on the host"
}

# codex and agy: start boxed, still running after 5 s, stop ends them and removes their scratch.
check_start_stop() {
  local h=$1 id=$1-box
  if ! start_on "$h" "$id" "$WORK/$h"; then report FAIL "$h" "start" "$WHY"; return; fi
  if [ "$h" = agy ] && wait_for 20 has_conversation "$id"; then
    AGY_CONVERSATIONS+=("$(agy_conversation "$id")")
  fi
  check "$h" "start" boxed_running "$id" "$AGENT_PID"
  check "$h" "stop" stop_agent "$id"
}
boxed_running() {
  wait_for 5 box_pid "$1" >/dev/null || { WHY="$1: no process in a box"; return 1; }
  WHY="$1: pid $(box_pid "$1") runs in its box"
  sleep 5
  alive "$2" || { WHY="$WHY; exited within 5 s: $(tail -c 300 "$ATM_CORE_HOME/agents/$1/out" 2>/dev/null)"; return 1; }
  WHY="$WHY; still runs after 5 s"
}

# --- cleanup ---------------------------------------------------------------------------------------------

# end_launcher PID:START: SIGTERM a launcher this script started (only if the pid still has that start
# time), then SIGKILL its session's leftovers unless the pid now belongs to someone else.
end_launcher() {
  local pid=${1%%:*} start=${1#*:} now
  now=$(starttime "$pid" || true)
  if [ "$now" = "$start" ]; then
    kill -TERM "$pid" 2>/dev/null || true
    wait_for 7 session_empty "$pid" && return 0
    now=$(starttime "$pid" || true)
  fi
  if [ -z "$now" ] || [ "$now" = "$start" ]; then
    pkill -KILL -s "$pid" 2>/dev/null || true
  fi
}

cleanup() {
  set +e
  local id entry
  [ -z "$LISTENER" ] || { kill "$LISTENER"; wait "$LISTENER"; } 2>/dev/null
  if [ -n "$ATMD_PID" ]; then
    for id in "${STARTED[@]}"; do
      [ -e "$(record "$id")" ] && { keep_out "$id"; "$ATM" stop "$id" >/dev/null 2>&1; }
    done
  fi
  atmd_down
  for entry in "${LAUNCHERS[@]}"; do [ -z "$entry" ] || end_launcher "$entry"; done
  for entry in "${GRANDS[@]}"; do
    [ "$(starttime "${entry%%:*}")" = "${entry#*:}" ] && kill -KILL "${entry%%:*}" 2>/dev/null
  done
  if [ "$FAILS" -gt 0 ]; then
    cp "$ATM_CORE_HOME/atmd.err" "$KEEP/" 2>/dev/null
    # Starts that exited at once leave their out file only here.
    find "$ATM_CORE_HOME/agents" -name 'out*' -type f 2>/dev/null | while read -r f; do
      id=${f#"$ATM_CORE_HOME/agents/"}
      cp "$f" "$KEEP/${id%%/*}.${f##*/}"
    done
    echo "kept out files and atmd.err: $KEEP"
  else
    rm -rf "$KEEP"
  fi
  rm -rf "$ATM_CORE_HOME" "$TEMP"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- run -------------------------------------------------------------------------------------------------

mkdir -p "$WORK"/{bare,claude,pi,codex,agy,grand,worker,mgr,mgr-ro,shared/w,offline,perm-claude,perm-pi,perm-agy} \
  "$TEMP/outside"
git init -q "$WORK/bare"
BARE=
atmd_up || { echo "$WHY" >&2; exit 1; }

check claude 1 check_1
check_2 claude
check_2 pi
check claude 3 check_3
check_4
check all 5 check_5
if [ -n "$BARE" ]; then
  check_6
  check_7
else
  report FAIL all "6, 7" "they need the agent of check 1"
fi
check_8 claude
check_8 pi
check_8 agy
check_start_stop codex
check_start_stop agy

if [ ${#AGY_CONVERSATIONS[@]} -gt 0 ]; then
  echo "agy conversations left in the owner's store: ${AGY_CONVERSATIONS[*]}"
fi
if [ "$FAILS" -eq 0 ]; then
  echo "acceptance-sandbox: all checks passed"
else
  echo "acceptance-sandbox: $FAILS check(s) failed"
  exit 1
fi
