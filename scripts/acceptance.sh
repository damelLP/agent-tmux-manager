#!/usr/bin/env bash
# Acceptance: the design's six "Done when" checks against the real harnesses (plan Task 12).
#   scripts/acceptance.sh [claude] [pi] [codex] [agy]     (default: all four)
# Prints PASS or FAIL per check and exits 1 on any FAIL. Runs its own atmd on a temp ATM_CORE_HOME and
# never touches the owner's live ATM. Agents inherit atmd's environment, and the owner's claude hooks and
# pi-atm extension find the live ATM through ATM_SOCKET, so atmd runs with ATM_SOCKET pointing at a path
# in the temp folder that nothing listens on (chief's call). atm-core itself never reads ATM_SOCKET.
# Every agent runs boxed in bwrap by atmd itself (sandbox plan, Task s9). atm-sandbox refuses work folders
# under /tmp or the state folder, so the agents' work folders are in a temp folder in $HOME instead.
# agy has no switch to keep a session off disk: every agy agent started here leaves one conversation in
# the owner's agy store (owner's call, 2 Dec 2026: keep them). Their ids are printed at the end.
set -euo pipefail
unset ATM_SOCKET ATM_AGENT

cd "$(dirname "$0")/.."
cargo build
ATM=$PWD/target/debug/atm
ATMD=$PWD/target/debug/atmd

HARNESSES=()
for arg in "$@"; do
  case $arg in
    claude | pi | codex | agy) HARNESSES+=("$arg") ;;
    *) echo "usage: $0 [claude] [pi] [codex] [agy]" >&2; exit 2 ;;
  esac
done
[ ${#HARNESSES[@]} -gt 0 ] || HARNESSES=(claude pi codex agy)

ATM_CORE_HOME=$(mktemp -d)
export ATM_CORE_HOME
WORK=$(mktemp -d "$HOME/atm-acceptance.XXXXXX")
WORK=$(cd "$WORK" && pwd -P)

ATMD_PID=
STARTED=()   # ids this script started
LAUNCHERS=() # "pid:start" of each launcher this script started
SLEEPS=()    # "pid:start" of each stand-in stranger
AGY_CONVERSATIONS=() # ids of the conversations agy saved for the agents this script started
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
  ATM_SOCKET=$ATM_CORE_HOME/no-live-atm.sock "$ATMD" 2>>"$ATM_CORE_HOME/atmd.err" &
  ATMD_PID=$!
  local out tries=50
  while [ "$tries" -gt 0 ]; do
    alive "$ATMD_PID" || { echo "atmd exited; see $ATM_CORE_HOME/atmd.err" >&2; return 1; }
    out=$("$ATM" stop acceptance-probe 2>&1 || true)
    case $out in *"is not running"*) ;; *) return 0 ;; esac
    sleep 0.1
    tries=$((tries - 1))
  done
  echo "atmd did not answer within 5 s" >&2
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

# start_agent ATM-START-ARGS...: sets AGENT_ID and AGENT_PID, or WHY and returns 1.
start_agent() {
  local out
  if ! out=$("$ATM" start "$@" 2>&1); then WHY=$out; return 1; fi
  if [[ $out =~ ^([^ ]+)\ started\ \(pid\ ([0-9]+)\)$ ]]; then
    AGENT_ID=${BASH_REMATCH[1]}
    AGENT_PID=${BASH_REMATCH[2]}
  else
    WHY="unexpected output: $out"
    return 1
  fi
  STARTED+=("$AGENT_ID")
  AGENT_LAUNCHER=$(field "$AGENT_ID" '"\(.launcher.pid):\(.launcher.start)"')
  [ -z "$AGENT_LAUNCHER" ] || LAUNCHERS+=("$AGENT_LAUNCHER")
}

# send ID LINE: write one line to the agent's input pipe.
send() {
  local in=$ATM_CORE_HOME/agents/$1/in
  [ -p "$in" ] || return 1
  timeout 5 sh -c 'printf "%s\n" "$2" >"$1"' sh "$in" "$2"
}

# Lines of `out` as JSON, skipping anything else (stderr shares the file).
json_out() { jq -cR 'fromjson? // empty' "$ATM_CORE_HOME/agents/$1/out" 2>/dev/null; }

# Captured: claude 2.1.334, 2026-12-02: the stream-json "init" line names the model once a user line is read.
claude_model() { json_out "$1" | jq -r 'select(.type == "system" and .subtype == "init") | .model' | head -1; }
# Captured: pi 1.6.1, 2026-12-02: get_state answers {"type":"response","id":..,"data":{"model":{provider,id}}}.
pi_model() {
  json_out "$1" | jq -r 'select(.type == "response" and .id == "s") | "\(.data.model.provider)/\(.data.model.id)"' | head -1
}
# Captured: agy 1.5.22, 2026-12-02: the "init" event comes before any input and names the model and the
# conversation.
agy_model() { json_out "$1" | jq -r 'select(.event == "init") | .init.model' | head -1; }
agy_conversation() { json_out "$1" | jq -r 'select(.event == "init") | .conversation_id' | head -1; }

# note_conversation HARNESS: remember the conversation the agy agent just started will leave behind.
note_conversation() {
  [ "$1" = agy ] || return 0
  wait_for 20 has_model_line agy "$AGENT_ID" || return 0
  AGY_CONVERSATIONS+=("$(agy_conversation "$AGENT_ID")")
}

has_model_line() { [ -n "$("$1"_model "$2")" ]; }

# in_box PID VAR=VALUE: a process under PID runs in a mount namespace other than this script's (the box)
# and has VAR=VALUE in its environment. Prints that process's pid.
in_box() {
  local pid=$1 want=$2 p mine queue
  mine=$(readlink /proc/self/ns/mnt)
  queue=("$pid")
  while [ ${#queue[@]} -gt 0 ]; do
    p=${queue[0]}
    queue=("${queue[@]:1}")
    if [ "$(readlink "/proc/$p/ns/mnt" 2>/dev/null)" != "$mine" ] &&
      tr '\0' '\n' <"/proc/$p/environ" 2>/dev/null | grep -Fxq "$want"; then
      echo "$p"
      return 0
    fi
    queue+=($(pgrep -P "$p" || true))
  done
  return 1
}

# check_agent HARNESS DIR MODEL [VAR=VALUE]: the agent just started runs in DIR, with MODEL (if not empty),
# and VAR=VALUE (if given) set by its wrapper inside the box. Sets WHY.
check_agent() {
  local h=$1 dir=$2 model=$3 want=${4:-} id=$AGENT_ID pid=$AGENT_PID cwd got boxed
  alive "$pid" || { WHY="$id: pid $pid is not running"; return 1; }
  cwd=$(readlink "/proc/$pid/cwd") || { WHY="$id: cannot read the cwd of pid $pid"; return 1; }
  [ "$cwd" = "$dir" ] || { WHY="$id: pid $pid runs in $cwd, want $dir"; return 1; }
  WHY="$id: pid $pid runs in $cwd"
  if [ -n "$want" ]; then
    wait_for 5 in_box "$pid" "$want" >/dev/null || { WHY="$WHY; no process in its box has $want"; return 1; }
    boxed=$(in_box "$pid" "$want")
    WHY="$WHY; pid $boxed in its box has $want"
  fi
  if [ -n "$model" ]; then
    case $h in
      claude)
        # A test script may write to the pipe until Task 16 replaces it (chief's call); atmd's code may not.
        send "$id" '{"type":"user","message":{"role":"user","content":"Reply with exactly: ok"}}' ||
          { WHY="$WHY; cannot write to its input pipe"; return 1; }
        wait_for 60 has_model_line claude "$id" || { WHY="$WHY; no init line within 60 s"; return 1; }
        got=$(claude_model "$id")
        [[ $got == *"$model"* ]] || { WHY="$WHY; init names model $got, want $model"; return 1; }
        ;;
      pi)
        send "$id" '{"type":"get_state","id":"s"}' || { WHY="$WHY; cannot write to its input pipe"; return 1; }
        wait_for 20 has_model_line pi "$id" || { WHY="$WHY; no get_state answer within 20 s"; return 1; }
        got=$(pi_model "$id")
        [ "$got" = "$model" ] || { WHY="$WHY; get_state names model $got, want $model"; return 1; }
        ;;
      agy)
        wait_for 20 has_model_line agy "$id" || { WHY="$WHY; no init line within 20 s"; return 1; }
        got=$(agy_model "$id")
        [ "$got" = "$model" ] || { WHY="$WHY; init names model $got, want $model"; return 1; }
        ;;
      codex)
        # Captured: codex-cli 0.167.0, 2026-12-02: the model is passed as -c model="M" on the command line.
        got=$(tr '\0' ' ' <"/proc/$pid/cmdline")
        [[ $got == *"model=\"$model\""* ]] || { WHY="$WHY; command line lacks model=\"$model\": $got"; return 1; }
        ;;
    esac
    WHY="$WHY; model $got"
  fi
}

# --- results ---------------------------------------------------------------------------------------------

report() {
  local status=$1 h=$2 line=$3
  shift 3
  printf '%-4s %-6s line %s: %s\n' "$status" "$h" "$line" "$*"
  if [ "$status" = FAIL ]; then FAILS=$((FAILS + 1)); fi
}

# check HARNESS LINE COMMAND...: PASS or FAIL with WHY.
check() {
  local h=$1 line=$2
  shift 2
  WHY=
  if "$@"; then report PASS "$h" "$line" "$WHY"; else report FAIL "$h" "$line" "$WHY"; fi
}

# --- the six lines ---------------------------------------------------------------------------------------

# line_1 HARNESS LABEL TAG BOXED WRAPPER...: line 1 (and line 5's part 1): start with defaults and with
# every option. The every-option start is id HARNESS-TAG and gets WRAPPER; the defaults start gets it
# only when BOXED is yes, and then both must show WRAPPER's VAR=VALUE inside the box. Leaves the ids it
# started in RUNNING.
line_1() {
  local h=$1 label=$2 tag=$3 boxed=$4
  shift 4
  local wrap=("$@") dir=$WORK/$h sub=$WORK/$h/sub model extra=() defaults=(--dir "$WORK/$h") want=
  model=$(model_of "$h")
  read -r -a extra <<<"$(extra_of "$h")"
  RUNNING=()

  [ "$h" = claude ] || defaults=(--harness "$h" "${defaults[@]}")
  if [ "$boxed" = yes ]; then
    defaults+=(--wrapper "${wrap[@]}")
    want=${wrap[-1]}
  fi
  if start_agent "${defaults[@]}"; then
    RUNNING+=("$AGENT_ID")
    note_conversation "$h"
    check "$h" "$label defaults" check_agent "$h" "$dir" "" "$want"
  else
    report FAIL "$h" "$label defaults" "atm start ${defaults[*]}: $WHY"
  fi

  local full=("$h-$tag" --harness "$h" --model "$model" --dir "$sub")
  full+=(--wrapper "${wrap[@]}" -- "${extra[@]}")
  if start_agent "${full[@]}"; then
    RUNNING+=("$AGENT_ID")
    note_conversation "$h"
    check "$h" "$label every option" check_agent "$h" "$sub" "$model" "$want"
  else
    report FAIL "$h" "$label every option" "atm start ${full[*]}: $WHY"
  fi
}

# Lines 2 and 3 for the ids in RUNNING: restart atmd, they still run, stop works and leaves nothing.
lines_2_3() {
  local h=$1 label2=$2 label3=$3 i id ok=yes left=yes out pids=() launchers=()
  if [ ${#RUNNING[@]} -eq 0 ]; then
    report FAIL "$h" "$label2" "no agent from line 1 is running"
    report FAIL "$h" "$label3" "no agent from line 1 is running"
    return
  fi
  for id in "${RUNNING[@]}"; do
    pids+=("$(field "$id" .agent.pid)")
    launchers+=("$(field "$id" .launcher.pid)")
  done

  WHY="atmd restarted;"
  atmd_down
  atmd_up || { ok=no; WHY="$WHY atmd did not come back;"; }
  for i in "${!RUNNING[@]}"; do
    id=${RUNNING[$i]}
    if alive "${pids[$i]}"; then WHY="$WHY $id still runs;"; else ok=no; WHY="$WHY $id (pid ${pids[$i]}) is gone;"; fi
    out=$("$ATM" stop "$id" 2>&1 || true)
    if [ "$out" = "$id stopped" ]; then WHY="$WHY stopped;"; else ok=no; WHY="$WHY stop said: $out;"; fi
  done
  if [ "$ok" = yes ]; then report PASS "$h" "$label2" "$WHY"; else report FAIL "$h" "$label2" "$WHY"; fi

  WHY=
  for i in "${!RUNNING[@]}"; do
    id=${RUNNING[$i]}
    if [ -z "${launchers[$i]}" ]; then
      left=no
      WHY="$WHY $id: its record was gone before stop;"
    elif session_empty "${launchers[$i]}"; then
      WHY="$WHY $id: launcher session ${launchers[$i]} empty;"
    else
      left=no
      WHY="$WHY $id: left in session ${launchers[$i]}: $(pgrep -s "${launchers[$i]}" | tr '\n' ' ');"
    fi
    if no_record "$id"; then WHY="$WHY record gone;"; else left=no; WHY="$WHY record still there;"; fi
  done
  if [ "$left" = yes ]; then report PASS "$h" "$label3" "$WHY"; else report FAIL "$h" "$label3" "$WHY"; fi
}

# Line 4: an agent that exits by itself leaves the registry.
line_4() {
  local h=$1 extra=() launcher
  read -r -a extra <<<"$(extra_of "$h")"
  if ! start_agent "$h-exit" --harness "$h" --model "$(model_of "$h")" --dir "$WORK/$h" -- "${extra[@]}"; then
    report FAIL "$h" 4 "atm start $h-exit: $WHY"
    return
  fi
  note_conversation "$h"
  launcher=${AGENT_LAUNCHER%%:*}
  kill -TERM "$AGENT_PID" 2>/dev/null || true
  if wait_for 3 no_record "$AGENT_ID"; then
    report PASS "$h" 4 "SIGTERM to pid $AGENT_PID; record gone within 3 s"
  else
    report FAIL "$h" 4 "SIGTERM to pid $AGENT_PID; record still there after 3 s"
  fi
  [ -z "$launcher" ] || wait_for 10 session_empty "$launcher" || true
}

# Line 6: a stale entry whose pids now belong to a stranger; stop must not touch the stranger.
line_6() {
  local h=$1 extra=() rec real sleeper sstart out
  read -r -a extra <<<"$(extra_of "$h")"
  if ! start_agent "$h-stale" --harness "$h" --model "$(model_of "$h")" --dir "$WORK/$h" -- "${extra[@]}"; then
    report FAIL "$h" 6 "atm start $h-stale: $WHY"
    return
  fi
  note_conversation "$h"
  rec=$(record "$AGENT_ID")
  real=$AGENT_LAUNCHER
  [ -n "$real" ] || { report FAIL "$h" 6 "$AGENT_ID has no record"; return; }
  atmd_down
  sleep 300 &
  sleeper=$!
  sstart=$(starttime "$sleeper")
  SLEEPS+=("$sleeper:$sstart")
  jq --argjson p "$sleeper" --argjson s "$((sstart + 1))" \
    '.launcher = {pid: $p, start: $s} | .agent = {pid: $p, start: $s}' "$rec" >"$rec.new"
  mv "$rec.new" "$rec"
  if ! atmd_up; then
    report FAIL "$h" 6 "atmd did not come back"
    return
  fi
  out=$("$ATM" stop "$AGENT_ID" 2>&1 || true)
  if [ "$(starttime "$sleeper")" = "$sstart" ] && alive "$sleeper"; then
    case $out in
      *"no agent '$AGENT_ID'"* | *"$AGENT_ID was not running"*)
        report PASS "$h" 6 "stop said: $out; the stranger (pid $sleeper) still runs" ;;
      *) report FAIL "$h" 6 "the stranger still runs, but stop said: $out" ;;
    esac
  else
    report FAIL "$h" 6 "the stranger (pid $sleeper) is gone; stop said: $out"
  fi
  kill "$sleeper" 2>/dev/null || true
  wait "$sleeper" 2>/dev/null || true
  # The real agent lost its entry; end it through its launcher, which the script started.
  end_launcher "$real"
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

extra_of() {
  case $1 in
    claude) echo --no-session-persistence ;;
    pi) echo --no-session --no-extensions ;;
    codex | agy) echo ;;
  esac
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
  if [ -n "$ATMD_PID" ]; then
    for id in "${STARTED[@]}"; do
      [ -e "$(record "$id")" ] && "$ATM" stop "$id" >/dev/null 2>&1
    done
  fi
  atmd_down
  for entry in "${LAUNCHERS[@]}"; do end_launcher "$entry"; done
  for entry in "${SLEEPS[@]}"; do
    [ "$(starttime "${entry%%:*}")" = "${entry#*:}" ] && kill -KILL "${entry%%:*}" 2>/dev/null
  done
  rm -rf "$ATM_CORE_HOME" "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- run -------------------------------------------------------------------------------------------------

atmd_up
for h in "${HARNESSES[@]}"; do
  mkdir -p "$WORK/$h/sub"
  line_1 "$h" 1 full no /usr/bin/env
  lines_2_3 "$h" 2 3
  line_4 "$h"
  # --wrapper runs inside the box, in front of the harness.
  line_1 "$h" "5 (1)" box yes /usr/bin/env ATM_WRAP_CHECK=1
  lines_2_3 "$h" "5 (2)" "5 (3)"
  line_6 "$h"
done

if [ ${#AGY_CONVERSATIONS[@]} -gt 0 ]; then
  echo "agy conversations left in the owner's store: ${AGY_CONVERSATIONS[*]}"
fi
if [ "$FAILS" -eq 0 ]; then
  echo "acceptance: all checks passed (${HARNESSES[*]})"
else
  echo "acceptance: $FAILS check(s) failed (${HARNESSES[*]})"
  exit 1
fi
