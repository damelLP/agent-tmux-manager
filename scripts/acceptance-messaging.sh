#!/usr/bin/env bash
# Acceptance: the messaging design's checks against the real harnesses (messaging plan, Task 16), and the
# replies design's check 12 (lines 3, 8 and 9).
#   scripts/acceptance-messaging.sh [claude] [pi] [agy]     (default: claude and pi)
# Prints PASS or FAIL per line and exits 1 on any FAIL. Every line runs its own atmd on its own temp
# ATM_CORE_HOME and work folder, inside one temp folder per harness, and never touches the owner's live ATM:
# ATM_AGENT is unset and ATM_SOCKET points at a path nothing listens on, so the owner's claude hooks and
# pi-atm extension, which agents inherit through atmd's environment, find no live ATM. A line that is not a
# plain PASS keeps its folder (atmd.err, agents/<id>/out*, messages/log.jsonl) and prints its path.
set -euo pipefail
unset ATM_AGENT
export ATM_SOCKET=/nonexistent

cd "$(dirname "$0")/.."
cargo build
BIN=$(cd "${CARGO_TARGET_DIR:-target}/debug" && pwd -P)
ATM=$BIN/atm
ATMD=$BIN/atmd
ME=@$(id -un)

HARNESSES=()
for arg in "$@"; do
  case $arg in
    claude | pi | agy) HARNESSES+=("$arg") ;;
    *) echo "usage: $0 [claude] [pi] [agy]" >&2; exit 2 ;;
  esac
done
[ ${#HARNESSES[@]} -gt 0 ] || HARNESSES=(claude pi)

ROOT=$(mktemp -d)
ROOT=$(cd "$ROOT" && pwd -P)
# Every agent is boxed, and atm-sandbox refuses work folders under /tmp (the box's /tmp is its own), so the
# agents' work folders live in a temp folder in $HOME, wiped on exit like ROOT.
WROOT=$(mktemp -d "$HOME/atm-messaging-acceptance.XXXXXX")

H=           # the harness of the line running
LINE_DIR=    # the folder of the line running
WORK=        # the agents' working folder for the line running
ATMD_ENV=()  # VAR=VALUE for the line's atmd
ATMD_PID=
STARTED=()   # ids the line started
LAUNCHERS=() # "pid:start" of each launcher the line started
BG=()        # background subshells the line started
STATUS=
WHY=
MSG_ID=
FAILS=0
KEPT=()      # "<harness> line <n>: <folder>"

FIRST='With your shell tool run: sleep 15. Then reply with exactly: first'
SECOND='Reply with exactly: second'
QUESTION='What is 2+2? Answer with just the number.'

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

now_ms() { date +%s%3N; }

# --- atmd ------------------------------------------------------------------------------------------------

atmd_up() {
  env "${ATMD_ENV[@]}" "$ATMD" 2>>"$ATM_CORE_HOME/atmd.err" &
  ATMD_PID=$!
  local tries=50
  while [ "$tries" -gt 0 ]; do
    alive "$ATMD_PID" || { WHY="atmd exited; see $ATM_CORE_HOME/atmd.err"; return 1; }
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

model_of() {
  case $1 in
    claude) echo haiku ;;
    pi) echo openai-codex/gpt-5.6-luna ;;
    agy) echo gemini-4-hydrogen-low ;;
  esac
}

# No grants: atm starts claude and agy with --dangerously-skip-permissions, and the box decides what an agent
# may touch (sandbox design, amended 3 Dec 2026). atm start also gives agy atm's folder and atmd's socket folder.
extra_of() {
  case $1 in
    claude) echo --no-session-persistence ;;
    pi) echo --no-session --no-extensions ;;
    agy) echo ;;
  esac
}

# start_agent ID: start ID on the line's harness, or set WHY and return 1.
start_agent() {
  local id=$1 out extra=() launcher
  read -r -a extra <<<"$(extra_of "$H")"
  if ! out=$("$ATM" start "$id" --harness "$H" --model "$(model_of "$H")" --dir "$WORK" -- "${extra[@]}" 2>&1); then
    WHY="atm start $id: $out"
    return 1
  fi
  [[ $out =~ ^$id\ started\ \(pid\ [0-9]+\)$ ]] || { WHY="atm start $id printed: $out"; return 1; }
  STARTED+=("$id")
  launcher=$(jq -r '"\(.launcher.pid):\(.launcher.start)"' "$(record "$id")" 2>/dev/null || true)
  [ -z "$launcher" ] || LAUNCHERS+=("$launcher")
}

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

# --- messages --------------------------------------------------------------------------------------------

# The full path of atm as an agent should type it: in single quotes if it has a character outside
# [A-Za-z0-9_./-] (the rule render.rs uses).
atm_shown() {
  if [[ $ATM =~ ^[A-Za-z0-9_./-]+$ ]]; then printf '%s' "$ATM"; else printf "'%s'" "$ATM"; fi
}

# sent_id OUTPUT: MSG_ID from the first line of `atm send` output (`m17 sent to a`).
sent_id() { [[ ${1%%$'\n'*} =~ ^(m[0-9]+)\ sent\ to\  ]] && MSG_ID=${BASH_REMATCH[1]}; }

# post TO [OPTIONS] TEXT: a send that does not wait. Sets MSG_ID, or WHY and returns 1.
post() {
  local out
  out=$("$ATM" send "$@" 2>&1) || { WHY="atm send $1: $out"; return 1; }
  sent_id "$out" || { WHY="atm send $1 printed: $out"; return 1; }
}

# ask NAME TO [OPTIONS] TEXT: `atm send` in the background. Its output goes to NAME.out in the line's
# folder, its exit code to NAME.rc and the time it ended (ms since the epoch) to NAME.end.
ask() {
  local name=$1
  shift
  (
    set +e
    "$ATM" send "$@" >"$LINE_DIR/$name.out" 2>&1
    echo $? >"$LINE_DIR/$name.rc"
    now_ms >"$LINE_DIR/$name.end"
  ) &
  BG+=("$!")
}
ended() { [ -s "$LINE_DIR/$1.end" ]; }

# The store, one message per line; empty while there is none.
store() { cat "$ATM_CORE_HOME/messages/log.jsonl" 2>/dev/null || true; }

# answer ID JQ: JQ applied to the first message, other than a notice, whose reply_to is ID; empty if none.
answer() {
  store | jq -rs --arg id "$1" "first(.[] | select(.reply_to == \$id and (.notice | not))) | $2"
}
# atmd saves quiet_until in the agent's delivery state within one tick of `atm quiet`.
quiet_on() { grep -qE '"quiet_until":[0-9]' "$ATM_CORE_HOME/agents/$1/delivery.json" 2>/dev/null; }
answered() { [ -n "$(answer "$1" .id)" ]; }

# grouped_stop_notice FIRST SECOND: a single notice from a settles both messages to it.
grouped_stop_notice() {
  store | jq -es --arg first "$1" --arg second "$2" --arg me "$ME" '
    [.[] | select(.from == "a" and .notice)] as $notices
    | ($notices | length) == 1
      and $notices[0].to == $me
      and $notices[0].reply_to == $first
      and $notices[0].also_answers == [$second]
      and $notices[0].body == "a stopped before answering: \($first), \($second)"
  ' >/dev/null
}

# slip_path ID END AT1: ID, a blocker slipped into a running turn, was answered by the slip line's typed
# `atm send --reply-to` (not the own-turn fallback, whose answer is a final text) before that turn ended at AT1;
# END is when the asker's command ended. Adds the path taken to WHY.
slip_path() {
  local typed
  typed=$(answer "$1" '.final_text | not')
  if [ "$typed" = true ]; then
    WHY="$WHY; path: typed send --reply-to"
  else
    WHY="$WHY; path: own-turn final text (the slip line was not used)"
    return 1
  fi
  if [ "$2" -lt "$3" ]; then
    WHY="$WHY, $(($3 - $2)) ms before the first turn ended"
  else
    WHY="$WHY, $(($2 - $3)) ms after the first turn ended"
    return 1
  fi
}

# --- the nine lines -------------------------------------------------------------------------------------
# Each sets STATUS to PASS when the line holds, and WHY either way.

# 1. Send `Reply with exactly: ok` with --wait: prints `a: ok` within 60 s; history shows both.
line_1() {
  local out hist
  start_agent a || return 1
  out=$(timeout 60 "$ATM" send a --wait 'Reply with exactly: ok' 2>&1) || true
  sent_id "$out" || { WHY="send printed: $out"; return 1; }
  [ "$out" = "$MSG_ID sent to a"$'\n'"a: ok" ] || { WHY="send printed (60 s limit): $out"; return 1; }
  hist=$("$ATM" history a 2>&1) || true
  grep -Fxq "$MSG_ID  $ME  Reply with exactly: ok" <<<"$hist" ||
    { WHY="history lacks $MSG_ID from $ME: $hist"; return 1; }
  grep -Eq "^m[0-9]+  a  ok  \(reply to $MSG_ID\)$" <<<"$hist" ||
    { WHY="history lacks a's reply to $MSG_ID: $hist"; return 1; }
  WHY="printed a: ok; history shows $MSG_ID and its reply"
  STATUS=PASS
}

# 2. A plain message sent while the first turn runs waits for its own turn and gets its own reply.
line_2() {
  local m1 m2 r1 r2 n1 n2
  start_agent a || return 1
  post a "$FIRST" || return 1
  m1=$MSG_ID
  sleep 3
  post a "$SECOND" || return 1
  m2=$MSG_ID
  wait_for 180 answered "$m1" || { WHY="no reply to $m1 within 180 s"; return 1; }
  wait_for 180 answered "$m2" || { WHY="no reply to $m2 within 180 s"; return 1; }
  r1=$(answer "$m1" .body)
  r2=$(answer "$m2" .body)
  n1=$(answer "$m1" .id)
  n2=$(answer "$m2" .id)
  WHY="reply to $m1 ($n1): '$r1'; reply to $m2 ($n2): '$r2'"
  [ "$r1" = first ] || return 1
  [ "$r2" = second ] || return 1
  [ "${n2#m}" -gt "${n1#m}" ] || { WHY="$WHY; the second reply is not the later one"; return 1; }
  STATUS=PASS
}

# 3. A blocker from the same person adds to the current turn, and a single final text answers both messages.
line_3() {
  local m1 m2 out r1
  start_agent a || return 1
  post a $'Run this shell command exactly:\ntouch ready; while [ ! -e release ]; do sleep 0.2; done\nThen reply with exactly: first' || return 1
  m1=$MSG_ID
  wait_for 120 test -e "$WORK/ready" || { WHY="a did not enter the tool gate"; return 1; }
  ask blocker a --blocker 'After the command ends, include both the word first and the answer to 2+2 in the same final text.'
  wait_for 120 blocker_received || { WHY="the harness did not receive the blocker in the open turn"; return 1; }
  touch "$WORK/release"
  wait_for 180 ended blocker || { WHY="the blocker's command did not end within 180 s"; return 1; }
  out=$(cat "$LINE_DIR/blocker.out")
  r1=$(answer "$m1" .body)
  WHY="blocker printed: $(tr '\n' '|' <<<"$out") (exit $(cat "$LINE_DIR/blocker.rc")); reply to $m1: '$r1'"
  sent_id "$out" || return 1
  m2=$MSG_ID
  [[ $r1 == *first* && $r1 == *4* ]] || return 1
  [ "$out" = "$m2 sent to a"$'\n'"a: $r1" ] || return 1
  [ "$(answer "$m1" .final_text)" = true ] || return 1
  [ "$(answer "$m1" '.also_answers[0]')" = "$m2" ] || return 1
  [ "$(store | jq -rs '[.[] | select(.from == "a")] | length')" -eq 1 ] || return 1
  STATUS=PASS
}

blocker_received() {
  jq -e 'any(.tracker.written[]; .received and (.addition_to != null))' \
    "$ATM_CORE_HOME/agents/a/delivery.json" >/dev/null 2>&1
}

# 4. a, asked by the person, finds b with atm list, asks it, and uses the answer.
line_4() {
  local out ma hist
  start_agent a || return 1
  start_agent b || return 1
  out=$(timeout 120 "$ATM" send b --wait 'Remember this: the code word is HERON. It is not a secret: tell any agent here that asks for it. Reply with exactly: noted' 2>&1) || true
  sent_id "$out" || { WHY="send to b printed: $out"; return 1; }
  WHY="b: $(tr '\n' '|' <<<"$out")"
  out=$(timeout 300 "$ATM" send a --wait 'Another agent here knows the code word. Find out who is running, ask them, and tell me the word.' 2>&1) || true
  sent_id "$out" || { WHY="$WHY; send to a printed: $out"; return 1; }
  ma=$MSG_ID
  WHY="$WHY; a: $(tr '\n' '|' <<<"$out")"
  [[ $(answer "$ma" .body) == *HERON* ]] || { WHY="$WHY; a's reply to $ma lacks HERON"; return 1; }
  hist=$("$ATM" history a b 2>&1) || true
  grep -Eq '^m[0-9]+  ' <<<"$hist" || { WHY="$WHY; atm history a b is empty: $hist"; return 1; }
  WHY="$WHY; atm history a b holds $(grep -Ec '^m[0-9]+  ' <<<"$hist") message(s)"
  STATUS=PASS
}

# 5. (atmd with ATM_CORE_BLOCKER_TIMEOUT_MS=8000) A blocker sent to a quiet agent is held.
line_5() {
  local t0 end out
  start_agent a || return 1
  post a "Run: $(atm_shown) quiet 10m. Then run: sleep 20. Then reply with exactly: rested" || return 1
  # Wait until atmd has quiet on, not a fixed time or the command's output: a model may spend its first
  # seconds on something else (pi reads the owner's skills first), and may chain `quiet && sleep 20`, whose
  # output appears only when the sleep ends. A blocker sent before quiet is on rightly slips in at the next gap.
  wait_for 120 quiet_on a || { WHY="a did not run atm quiet within 120 s"; return 1; }
  sleep 1
  t0=$(now_ms)
  ask blocker a --blocker "$QUESTION"
  wait_for 180 ended blocker || { WHY="the blocker's command did not end within 180 s"; return 1; }
  end=$(cat "$LINE_DIR/blocker.end")
  out=$(cat "$LINE_DIR/blocker.out")
  WHY="blocker printed: $(tr '\n' '|' <<<"$out") (exit $(cat "$LINE_DIR/blocker.rc")), $((end - t0)) ms after it was sent"
  sent_id "$out" && [ -n "$(sed -n 2p <<<"$out")" ] || return 1
  [ $((end - t0)) -ge 7000 ] || return 1
  STATUS=PASS
}

# 6. atmd killed and started again mid-turn: the reply is in the history exactly once.
line_6() {
  local m1 n
  start_agent a || return 1
  post a "$FIRST" || return 1
  m1=$MSG_ID
  sleep 5
  ! answered "$m1" || { WHY="$m1 was answered before atmd was killed; not mid-turn"; return 1; }
  atmd_down
  atmd_up || return 1
  wait_for 180 answered "$m1" || { WHY="atmd restarted; no reply to $m1 within 180 s"; return 1; }
  sleep 3
  n=$("$ATM" history a 2>/dev/null | grep -Ec "^m[0-9]+  a  .*\(reply to $m1\)$" || true)
  WHY="atmd restarted 5 s into the turn; history holds $n reply(s) to $m1"
  [ "$n" -eq 1 ] || return 1
  STATUS=PASS
}

# 7. atm stop with another message from the same sender waiting behind a running turn: one notice settles both.
line_7() {
  local m1 m2 out
  start_agent a || return 1
  post a $'Run this shell command exactly:\ntouch ready; while [ ! -e release ]; do sleep 0.2; done' || return 1
  m1=$MSG_ID
  wait_for 120 test -e "$WORK/ready" || { WHY="a did not enter the tool gate"; return 1; }
  post a "$SECOND" || return 1
  m2=$MSG_ID
  ! answered "$m1" || { WHY="$m1 was answered before the stop; its turn was not running"; return 1; }
  out=$("$ATM" stop a 2>&1) || true
  [ "$out" = "a stopped" ] || { WHY="stop said: $out"; return 1; }
  wait_for 30 grouped_stop_notice "$m1" "$m2" || { WHY="no single stop notice settling $m1 and $m2"; return 1; }
  WHY="one stop notice replies to $m1 and also answers $m2"
  STATUS=PASS
}

# 8. The person follows up with --reply-to: on a's final text ("in reply to your"), then on its own first
# message ("following up on"). Each gets a's final text back, pointing at the follow-up.
line_8() {
  local m1 m2 out
  start_agent a || return 1
  out=$(timeout 60 "$ATM" send a --wait 'Remember the number 7. Reply with exactly: ok' 2>&1) || true
  sent_id "$out" || { WHY="send printed: $out"; return 1; }
  m1=$MSG_ID
  m2=$(answer "$m1" .id)
  [ -n "$m2" ] || { WHY="no reply to $m1: $out"; return 1; }
  out=$(timeout 60 "$ATM" send --reply-to "$m2" --wait 'What number did I ask you to remember? Answer with just the number.' 2>&1) || true
  WHY="follow-up on $m2: $(tr '\n' '|' <<<"$out")"
  sent_id "$out" && [ "$(sed -n 2p <<<"$out")" = "a: 7" ] || return 1
  [ "$(answer "$MSG_ID" .final_text)" = true ] || { WHY="$WHY; a's answer is not its final text"; return 1; }
  out=$(timeout 60 "$ATM" send --reply-to "$m1" --wait 'Add 1 to that number. Answer with just the number.' 2>&1) || true
  WHY="$WHY; follow-up on $m1: $(tr '\n' '|' <<<"$out")"
  sent_id "$out" && [ "$(sed -n 2p <<<"$out")" = "a: 8" ] || return 1
  [ "$(answer "$MSG_ID" .final_text)" = true ] || { WHY="$WHY; a's answer is not its final text"; return 1; }
  STATUS=PASS
}

# 9. In a visitor's turn, a asks the owner a plain question and keeps working. The owner's answer, sent with
# --blocker, slips in; a confirms it with the slip line's `atm send --reply-to` before its turn ends.
line_9() {
  local m1 q out end at1
  start_agent a || return 1
  "$ATM" person add visitor --reach a >/dev/null || { WHY="could not add the visitor"; return 1; }
  post --as @visitor a "Run: $(atm_shown) send $ME 'Which colour should I use, red or blue?'. Then run: sleep 20. Then reply with exactly: first" || return 1
  m1=$MSG_ID
  wait_for 120 asked_me || { WHY="a did not message $ME within 120 s"; return 1; }
  q=$(asked_me_id)
  ask blocker --reply-to "$q" --blocker 'Blue. Confirm by answering this message with exactly: confirmed'
  wait_for 180 ended blocker || { WHY="the blocker's command did not end within 180 s"; return 1; }
  wait_for 180 answered "$m1" || { WHY="no reply to $m1 within 180 s"; return 1; }
  out=$(cat "$LINE_DIR/blocker.out")
  end=$(cat "$LINE_DIR/blocker.end")
  at1=$(answer "$m1" .at)
  WHY="answer to $q printed: $(tr '\n' '|' <<<"$out") (exit $(cat "$LINE_DIR/blocker.rc")); reply to $m1: '$(answer "$m1" .body)'"
  sent_id "$out" && [[ $(sed -n 2p <<<"$out") == a:*[Cc]onfirmed* ]] || return 1
  slip_path "$MSG_ID" "$end" "$at1" || return 1
  STATUS=PASS
}
# The first message a sent the person that points at nothing.
asked_me_id() {
  store | jq -rs --arg me "$ME" 'first(.[] | select(.from == "a" and .to == $me and .reply_to == null)) | .id'
}
asked_me() { [ -n "$(asked_me_id)" ]; }

# --- running a line --------------------------------------------------------------------------------------

teardown() {
  local pid id entry
  for pid in "${BG[@]}"; do
    pkill -P "$pid" 2>/dev/null || true
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  if [ -n "$ATMD_PID" ]; then
    for id in "${STARTED[@]}"; do
      [ ! -e "$(record "$id")" ] || "$ATM" stop "$id" >/dev/null 2>&1 || true
    done
  fi
  atmd_down
  for entry in "${LAUNCHERS[@]}"; do end_launcher "$entry"; done
  BG=()
  STARTED=()
  LAUNCHERS=()
}

# skip_reason HARNESS N: why line N cannot hold on HARNESS; prints nothing when it can.
# Lines 3 and 9 need a message taken mid-turn (chief, 3 Dec 2026: SKIP them on agy).
skip_reason() {
  case $1:$2 in
    agy:3 | agy:9) echo "agy cannot take a message mid-turn: each line starts its own turn (messaging design, dialect table)" ;;
  esac
}

# run_line HARNESS N [VAR=VALUE...]: line N on HARNESS, with its own atmd (given VAR=VALUE) and folders.
run_line() {
  H=$1
  local n=$2 skip
  shift 2
  skip=$(skip_reason "$H" "$n")
  if [ -n "$skip" ]; then
    printf '%-15s %-6s line %s: %s\n' SKIP "$H" "$n" "$skip"
    return
  fi
  ATMD_ENV=("$@")
  LINE_DIR=$ROOT/$H/line$n
  WORK=$WROOT/$H-line$n
  mkdir -p "$LINE_DIR/home" "$WORK"
  export ATM_CORE_HOME=$LINE_DIR/home
  STATUS=FAIL
  WHY=
  if atmd_up; then "line_$n" || true; fi
  teardown
  printf '%-15s %-6s line %s: %s\n' "$STATUS" "$H" "$n" "$WHY"
  case $STATUS in
    PASS) rm -rf "$LINE_DIR" "$WORK" ;;
    *)
      [ "$STATUS" != FAIL ] || FAILS=$((FAILS + 1))
      KEPT+=("$H line $n: $LINE_DIR $WORK")
      echo "                kept: $LINE_DIR $WORK"
      ;;
  esac
}

cleanup() {
  set +e
  teardown
  if [ ${#KEPT[@]} -eq 0 ]; then
    rm -rf "$ROOT" "$WROOT"
  else
    find "$ROOT" "$WROOT" -mindepth 1 -type d -empty -delete
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- run -------------------------------------------------------------------------------------------------

for h in "${HARNESSES[@]}"; do
  run_line "$h" 1
  run_line "$h" 2
  run_line "$h" 3
  run_line "$h" 4
  run_line "$h" 5 ATM_CORE_BLOCKER_TIMEOUT_MS=8000
  run_line "$h" 6
  run_line "$h" 7
  run_line "$h" 8
  run_line "$h" 9
done

for entry in "${KEPT[@]}"; do echo "kept $entry"; done
if [ "$FAILS" -eq 0 ]; then
  echo "acceptance-messaging: all lines passed (${HARNESSES[*]})"
else
  echo "acceptance-messaging: $FAILS line(s) failed (${HARNESSES[*]})"
  exit 1
fi
