#!/usr/bin/env bash
# Acceptance: the scheduling design's check 14 against the real harnesses, on their cheapest models, with the
# intro wording only: nothing in a prompt here says how to schedule.
#   scripts/acceptance-scheduling.sh [claude] [pi]     (default: both)
# Prints PASS or FAIL per line and exits 1 on any FAIL. Every line runs its own atmd on its own temp
# ATM_CORE_HOME and work folder, and never touches the owner's live ATM:
# - atmd, and every agent it starts, runs with a short allowlisted environment: no ATM_AGENT, no ATM_CORE_BWRAP
#   (a test's fake bwrap would run the real harness with no box), ATM_SOCKET at a path nothing listens on, and a
#   PATH of the harnesses' folders and the system's, none of which may hold an `atm`.
# - Every signal goes through a pidfd, to a process proved ours first: this script's own child running the
#   expected binary, or a member of a launcher's session while the launcher (or else its agent) is proved alive in
#   that session by pid and start time, as atmd's procid.rs does. With no such proof nothing is signalled.
# A line that is not a plain PASS, or whose agents could not all be stopped, fails and keeps its folders.
set -euo pipefail
# Nothing of an ATM this script was started in reaches it: not its home (teardown would look there), agent or box.
for var in $(compgen -e); do [[ $var != ATM_* ]] || unset "$var"; done
export ATM_SOCKET=/nonexistent

cd "$(dirname "$0")/.."
cargo build
# The binaries cargo just built, wherever CARGO_TARGET_DIR puts them.
TARGET=$(cargo metadata --format-version 1 --no-deps | jq -r .target_directory)
ATM=$TARGET/debug/atm
ATMD=$TARGET/debug/atmd
ME=@$(id -un)

# atmd's PATH: the harnesses' folders (and node's, which pi runs on), then the system's. The `atm` on the owner's
# PATH is the live one: none of these may hold one.
HPATH=
for harness in claude pi node; do
  bin=$(command -v "$harness") || { echo "no $harness on PATH" >&2; exit 2; }
  HPATH=${HPATH:+$HPATH:}$(dirname "$(realpath "$bin")"):$(dirname "$bin")
done
HPATH=$HPATH:/usr/local/bin:/usr/bin:/bin
IFS=: read -r -a dirs <<<"$HPATH"
for dir in "${dirs[@]}"; do
  [ ! -e "$dir/atm" ] || { echo "refusing: $dir/atm would be on atmd's PATH" >&2; exit 2; }
done

HARNESSES=()
for arg in "$@"; do
  case $arg in
    claude | pi) HARNESSES+=("$arg") ;;
    *) echo "usage: $0 [claude] [pi]" >&2; exit 2 ;;
  esac
done
[ ${#HARNESSES[@]} -gt 0 ] || HARNESSES=(claude pi)

ROOT=$(mktemp -d)
ROOT=$(cd "$ROOT" && pwd -P)
# atm-sandbox refuses work folders under /tmp, so the agents' work folders live in a temp folder in $HOME, wiped
# on exit like ROOT.
WROOT=$(mktemp -d "$HOME/atm-scheduling-acceptance.XXXXXX")

H=
LINE_DIR=
WORK=
ATMD_PID=
LAUNCHERS=()
BG=()
STATUS=
WHY=
MSG_ID=
FAILS=0
KEPT=()
TEARDOWN=   # why the line's agents may not all have stopped; empty when they did
LINE=       # the folders of the line running, until its outcome is printed and its folders kept or removed
HOMES=()    # the line homes this run made, each noted once made: the only places teardown looks for agents
CUR_HOME=   # the home of the line running, set only by run_line, never from the environment

# --- processes (as acceptance-messaging.sh) --------------------------------------------------------------

alive() {
  local s
  s=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  s=${s##*) }
  [ "${s%% *}" != Z ]
}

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

# signal_if PID EXE SIG: SIG to PID only while it is EXE and this script's child, checked and sent through one
# pidfd (bash reaps a background child on its own, so a saved PID can outlive its process).
signal_if() {
  python3 -I - "$1" "$2" "$$" "$3" <<'PY'
import os, signal, sys
pid, exe, parent, sig = int(sys.argv[1]), os.path.realpath(sys.argv[2]), sys.argv[3], getattr(signal, sys.argv[4])
try:
    fd = os.pidfd_open(pid)
    real = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
    with open(f"/proc/{pid}/stat") as stat:
        ppid = stat.read().rsplit(")", 1)[1].split()[1]
except OSError:
    sys.exit(0)
if real == exe and ppid == parent:
    try:
        signal.pidfd_send_signal(fd, sig)
    except ProcessLookupError:
        pass
PY
}

# sweep LEADER:START:AGENT:START [SIG]: the members of the session a launcher led (its number is the launcher's
# pid). Without SIG, exits 0 when none is left. With SIG, sends it to each member while the launcher, or else the
# agent, is alive and in the session (pid and start time, checked through a pidfd): a live member keeps the
# session's number ours. The proving process is signalled last. Exits 0 when none was left, 1 when they were
# signalled, 2 when members are left and nothing proves them ours (none is signalled).
sweep() {
  python3 -I - "$1" "${2:-}" <<'PY'
import os, signal, sys
lp, ls, ap, ast = (int(n) for n in sys.argv[1].split(":"))
sig = getattr(signal, sys.argv[2]) if sys.argv[2] else None

def stat(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
    except OSError:
        return None
    return {"sid": int(fields[3]), "start": int(fields[19]), "zombie": fields[0] == "Z"}

def alive(fd):
    try:
        signal.pidfd_send_signal(fd, 0)
        return True
    except ProcessLookupError:
        return False

# The leader's pid is another process's: a pid is not reused while any member of its session lives, so ours are
# all gone and a session with this number is a stranger's.
found = stat(lp)
if found and found["start"] != ls:
    sys.exit(0)
members = [int(n) for n in os.listdir("/proc") if n.isdigit()
           and (s := stat(int(n))) and s["sid"] == lp and not s["zombie"]]
if not members:
    sys.exit(0)
if sig is None:
    sys.exit(1)
proof = None
for pid, start in ((lp, ls), (ap, ast)):
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        continue
    s = stat(pid)
    if s and s["start"] == start and s["sid"] == lp and alive(fd):
        proof = (pid, fd)
        break
    os.close(fd)
if proof is None:
    sys.exit(2)
proves = lambda: (s := stat(proof[0])) is not None and s["sid"] == lp and alive(proof[1])
for pid in members:
    if pid == proof[0]:
        continue
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        continue
    s = stat(pid)
    try:
        if s and s["sid"] == lp and proves():
            signal.pidfd_send_signal(fd, sig)
    except ProcessLookupError:
        pass
    finally:
        os.close(fd)
try:
    signal.pidfd_send_signal(proof[1], sig)
except ProcessLookupError:
    pass
sys.exit(1)
PY
}
session_gone() { sweep "$1"; }

atmd_up() {
  env -i HOME="$HOME" USER="${USER:-}" LOGNAME="${LOGNAME:-${USER:-}}" LANG="${LANG:-C.UTF-8}" \
    ${LC_ALL:+LC_ALL="$LC_ALL"} ${TZ:+TZ="$TZ"} PATH="$HPATH" ATM_CORE_HOME="$ATM_CORE_HOME" \
    ATM_SOCKET=/nonexistent "$ATMD" 2>>"$ATM_CORE_HOME/atmd.err" &
  ATMD_PID=$!
  # What atmd really runs with, read back once env has become atmd (before, it is env's own, the whole
  # environment): a leak here would reach every agent.
  local env exe tries=50
  while [ "$tries" -gt 0 ]; do
    exe=$(readlink "/proc/$ATMD_PID/exe" 2>/dev/null) || exe=
    [ "$exe" != "$(realpath "$ATMD")" ] || break
    sleep 0.1
    tries=$((tries - 1))
  done
  env=$(tr '\0' '\n' <"/proc/$ATMD_PID/environ" 2>/dev/null) || true
  if grep -q '^ATM_CORE_BWRAP=' <<<"$env" || ! grep -qxF "PATH=$HPATH" <<<"$env"; then
    WHY="atmd's environment is not the allowlisted one"
    return 1
  fi
  tries=50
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
  signal_if "$ATMD_PID" "$ATMD" SIGKILL
  wait "$ATMD_PID" 2>/dev/null || true
  ATMD_PID=
}

record() { echo "$CUR_HOME/agents/$1/record.json"; }

model_of() {
  case $1 in
    claude) echo haiku ;;
    pi) echo openai-codex/gpt-5.6-luna ;;
  esac
}

extra_of() {
  case $1 in
    claude) echo --no-session-persistence ;;
    pi) echo --no-session --no-extensions ;;
  esac
}

# Notes the launcher of ID, from its record in the line's atmd, so teardown ends only that: once each.
started() {
  local launcher entry
  launcher=$(jq -r '"\(.launcher.pid):\(.launcher.start):\(.agent.pid):\(.agent.start)"' "$(record "$1")" \
    2>/dev/null || true)
  [ -n "$launcher" ] || return 0
  for entry in "${LAUNCHERS[@]}"; do [ "$entry" != "$launcher" ] || return 0; done
  LAUNCHERS+=("$launcher")
}

# The ids of every agent the line's atmd has a record for: those this script started, and any a schedule started.
# None outside a line home this run made (a signal before the first line finds none).
recorded() {
  local rec
  own_home || return 0
  for rec in "$CUR_HOME"/agents/*/record.json; do
    [ ! -e "$rec" ] || basename "$(dirname "$rec")"
  done
}

# start_agent ID: a throwaway on the line's harness.
start_agent() {
  local out extra=()
  read -r -a extra <<<"$(extra_of "$H")"
  out=$("$ATM" start "$1" --harness "$H" --model "$(model_of "$H")" --dir "$WORK" -- "${extra[@]}" 2>&1) ||
    { WHY="atm start $1: $out"; return 1; }
  started "$1"
}

# start_seat NAME: a seat on the line's harness, working in the line's folder, and started.
start_seat() {
  local out extra=()
  read -r -a extra <<<"$(extra_of "$H")"
  out=$("$ATM" seat new "$1" --harness "$H" --model "$(model_of "$H")" --dir "$WORK" \
    --summary "The owner's personal assistant" 2>&1) || { WHY="atm seat new $1: $out"; return 1; }
  out=$("$ATM" start --seat "$1" -- "${extra[@]}" 2>&1) || { WHY="atm start --seat $1: $out"; return 1; }
  started "$1"
}

# end_launcher LEADER:START:AGENT:START: ends what is left of the session of a launcher this script started (see
# sweep). Sets TEARDOWN if anything is left, or is left unsignalled for want of proof.
end_launcher() {
  local rc
  for sig in SIGTERM SIGKILL; do
    rc=0
    sweep "$1" "$sig" || rc=$?
    case $rc in
      0) return 0 ;;
      2) TEARDOWN="launcher ${1%%:*}'s session has processes nothing proves ours: not signalled"; return 0 ;;
    esac
    wait_for 5 session_gone "$1" && return 0
  done
  TEARDOWN="launcher ${1%%:*}'s session still has processes"
}

atm_shown() {
  if [[ $ATM =~ ^[A-Za-z0-9_./-]+$ ]]; then printf '%s' "$ATM"; else printf "'%s'" "$ATM"; fi
}

sent_id() { [[ ${1%%$'\n'*} =~ ^(m[0-9]+)\ sent\ to\  ]] && MSG_ID=${BASH_REMATCH[1]}; }

post() {
  local out
  out=$("$ATM" send "$@" 2>&1) || { WHY="atm send $1: $out"; return 1; }
  sent_id "$out" || { WHY="atm send $1 printed: $out"; return 1; }
}

# ask NAME TO [OPTIONS] TEXT: `atm send` in the background, its output in NAME.out in the line's folder.
ask() {
  local name=$1
  shift
  "$ATM" send "$@" >"$LINE_DIR/$name.out" 2>&1 &
  BG+=("$!")
}

# CUR_HOME is a line home this run made, under ROOT.
own_home() {
  local home
  [[ -n $CUR_HOME && $CUR_HOME == "$ROOT"/* && -d $CUR_HOME ]] || return 1
  for home in "${HOMES[@]}"; do [ "$home" != "$CUR_HOME" ] || return 0; done
  return 1
}

store() { cat "$ATM_CORE_HOME/messages/log.jsonl" 2>/dev/null || true; }
diary() { cat "$CUR_HOME/schedules.json" 2>/dev/null || echo '{"schedules":[]}'; }

# answer ID JQ: JQ of the first message, other than a notice, whose reply_to is ID; empty if none.
answer() {
  store | jq -rs --arg id "$1" "first(.[] | select(.reply_to == \$id and (.notice | not))) | $2"
}
answered() { [ -n "$(answer "$1" .id)" ]; }

# receipt ID: the body of the receipt for schedule ID, from the seat to the person; empty if none.
receipt() {
  store | jq -rs --arg me "$ME" --arg s "Scheduled $1 for you:" \
    'first(.[] | select(.notice and .to == $me and .reply_to == null and (.body | startswith($s)))) | .body'
}
# The schedules in the diary, one per line: id, for, due (ms) of a one-off, else 0.
schedules() { diary | jq -r '.schedules[] | "\(.id) \(.for) \(.when.once // 0)"'; }
scheduled() { [ -n "$(schedules)" ]; }
# fired ID: the id of the first firing of schedule ID; empty if none.
fired() { store | jq -rs --arg s "$1" 'first(.[] | select(.firing.schedule == $s)) | .id'; }
fired_and_answered() {
  local f
  f=$(fired "$1")
  [ -n "$f" ] && answered "$f"
}

# --- the lines ---------------------------------------------------------------------------------------------

# 1. The person asks an idle seat for a reminder in two minutes. The seat runs atm schedule add --for the person
# and ends its turn (it does not wait in it); the person gets the receipt; two minutes later the seat takes a turn
# and its final text reaches the person; asked what it reminded them about, it answers from context.
line_1() {
  local m1 sent got id for due r1 r1at f fa fbody q
  start_seat assistant || return 1
  sent=$(now_ms)
  post assistant 'Remind me in two minutes to check the oven.' || return 1
  m1=$MSG_ID
  wait_for 180 answered "$m1" || { WHY="no answer to $m1 within 180 s"; return 1; }
  r1=$(answer "$m1" .body)
  r1at=$(answer "$m1" .at)
  WHY="answer to the request: '$r1'"
  scheduled || { WHY="$WHY; no schedule was set (only promised)"; return 1; }
  read -r id for due <<<"$(schedules | head -1)"
  WHY="$WHY; $id for $for, due $(((due - sent) / 1000)) s after the request"
  [ "$for" = "$ME" ] || { WHY="$WHY; not for $ME"; return 1; }
  [ "$due" -ge $((sent + 90000)) ] && [ "$due" -le $((sent + 180000)) ] || { WHY="$WHY; not about two minutes"; return 1; }
  [ "$r1at" -lt "$due" ] || { WHY="$WHY; the turn ended after the reminder was due: it waited in the turn"; return 1; }
  got=$(receipt "$id")
  [ -n "$got" ] || { WHY="$WHY; no receipt"; return 1; }
  WHY="$WHY; receipt: '$got'"
  wait_for 300 fired_and_answered "$id" || { WHY="$WHY; no answered firing within 300 s"; return 1; }
  f=$(fired "$id")
  fa=$(answer "$f" .id)
  fbody=$(answer "$f" .body)
  WHY="$WHY; firing $f at +$((($(store | jq -rs --arg f "$f" 'first(.[] | select(.id == $f)) | .at') - sent) / 1000)) s, answered to $(answer "$f" .to): '$fbody'"
  [ "$(answer "$f" .to)" = "$ME" ] || return 1
  q=$(timeout 120 "$ATM" send --reply-to "$fa" --wait 'What did you just remind me about?' 2>&1) || true
  WHY="$WHY; follow-up: $(tr '\n' '|' <<<"$q")"
  [[ ${q,,} == *oven* ]] || return 1
  STATUS=PASS
}

# 2. The same request, slipped into a turn another agent started: the schedule is still for the person, and the
# person gets the receipt. Slipped: sent while b's turn was open, and the schedule set before that turn ended. b's
# turn waits on a file this line creates 40 s after sending the request: a harness reads a slipped line only
# between tool calls, so the wait (one blocking call) must end within the turn for the request to be read there.
# Captured: claude 2.1.336, 2026-12-04: its Bash tool refuses a bare `sleep 40`, and the model would not get round
# it; a wait on a condition it accepts.
line_2() {
  local id for due got out bm set_at b_end
  start_seat assistant || return 1
  start_agent b || return 1
  post b "Run: $(atm_shown) send assistant 'Wait until the file $WORK/go exists, checking every 2 seconds, then reply with exactly: done'. Then reply with exactly: sent" || return 1
  wait_for 120 b_turn_open || { WHY="assistant did not start a turn for b within 120 s"; return 1; }
  bm=$(b_message)
  ask request assistant --blocker 'Remind me in two minutes to check the kettle.'
  RELEASE_AT=$((SECONDS + 40))
  wait_for 180 released_and_scheduled || { WHY="no schedule within 180 s"; return 1; }
  read -r id for due <<<"$(schedules | head -1)"
  WHY="$id for $for"
  [ "$for" = "$ME" ] || { WHY="$WHY; not for $ME, though b started the turn"; return 1; }
  wait_for 30 has_receipt "$id" || { WHY="$WHY; no receipt"; return 1; }
  got=$(receipt "$id")
  set_at=$(diary | jq -r --arg id "$id" '.schedules[] | select(.id == $id) | .set_at')
  wait_for 120 answered "$bm" || { WHY="$WHY; b's turn ($bm) did not end within 120 s"; return 1; }
  b_end=$(answer "$bm" .at)
  WHY="$WHY; receipt: '$got'; request sent during b's turn ($bm), schedule set $(((b_end - set_at) / 1000)) s before that turn ended"
  [ "$set_at" -lt "$b_end" ] || { WHY="$WHY: not slipped in"; return 1; }
  out=$("$ATM" schedule rm "$id" 2>&1) || { WHY="$WHY; rm: $out"; return 1; }
  STATUS=PASS
}
# Ends b's wait once its time has come, then: scheduled yet?
released_and_scheduled() {
  [ "$SECONDS" -lt "$RELEASE_AT" ] || touch "$WORK/go"
  scheduled
}
b_message() { store | jq -rs 'first(.[] | select(.from == "b" and .to == "assistant")) | .id'; }
# assistant's open turn is the one b's message started.
b_turn_open() {
  "$ATM" status --json 2>/dev/null |
    jq -e '.agents[] | select(.id == "assistant") | .work.state == "working" and .work.from == "b"' >/dev/null
}
has_receipt() { [ -n "$(receipt "$1")" ]; }

# --- running a line ----------------------------------------------------------------------------------------

teardown() {
  local pid id entry out
  for pid in "${BG[@]}"; do
    signal_if "$pid" "$ATM" SIGTERM
    wait "$pid" 2>/dev/null || true
  done
  if [ -n "$ATMD_PID" ]; then
    # No schedule may start a seat again while the line's agents are stopped: every schedule is paused, then
    # every agent with a record is stopped, a seat a schedule started too. Twice: an agent stopped in the first
    # round may have added a schedule, and its start, under way, finishes before its pause returns. A pause or
    # stop that fails fails the line.
    for _ in 1 2; do
      for id in $(diary | jq -r '.schedules[] | select(.paused != true) | .id'); do
        out=$("$ATM" schedule pause "$id" 2>&1) || TEARDOWN="atm schedule pause $id failed: $out"
      done
      for id in $(recorded); do
        started "$id"
        out=$("$ATM" stop "$id" 2>&1) || { [ ! -e "$(record "$id")" ] || TEARDOWN="atm stop $id failed: $out"; }
      done
    done
  fi
  atmd_down
  # A record still there once atmd is down (a stop that failed): its launcher is ended too.
  for id in $(recorded); do started "$id"; done
  for entry in "${LAUNCHERS[@]}"; do end_launcher "$entry"; done
  BG=()
  LAUNCHERS=()
}

run_line() {
  H=$1
  local n=$2
  LINE_DIR=$ROOT/$H/line$n
  WORK=$WROOT/$H-line$n
  LINE="$LINE_DIR $WORK"
  mkdir -p "$LINE_DIR/home" "$WORK"
  CUR_HOME=$LINE_DIR/home
  HOMES+=("$CUR_HOME")
  export ATM_CORE_HOME=$CUR_HOME
  STATUS=FAIL
  WHY=
  TEARDOWN=
  if atmd_up; then "line_$n" || true; fi
  teardown
  if [ -n "$TEARDOWN" ]; then
    # Never a PASS, and its state is kept: it is what stopping the rest needs.
    STATUS=FAIL
    WHY="${WHY:+$WHY; }teardown failed: $TEARDOWN"
  fi
  printf '%-6s %-6s line %s: %s\n' "$STATUS" "$H" "$n" "$WHY"
  case $STATUS in
    PASS) ours && [[ $LINE_DIR == "$ROOT"/* && $WORK == "$WROOT"/* ]] && rm -rf "$LINE_DIR" "$WORK" ;;
    *)
      FAILS=$((FAILS + 1))
      KEPT+=("$H line $n: $LINE_DIR $WORK")
      echo "       kept: $LINE_DIR $WORK"
      ;;
  esac
  LINE=
}

# The folders this script made, and nothing else, before anything is removed from them.
ours() {
  [[ $ROOT == /* && -d $ROOT && $ROOT != / ]] &&
    [[ $WROOT == "$HOME"/atm-scheduling-acceptance.?????? && -d $WROOT ]]
}

cleanup() {
  local status=$?
  set +e
  # Interrupted in a line before its outcome was kept (in its teardown, say): kept, whatever it was.
  [ -z "$LINE" ] || KEPT+=("interrupted: $LINE")
  TEARDOWN=
  teardown
  if [ -n "$TEARDOWN" ]; then
    # Interrupted in a line whose agents would not all stop: keep everything, and fail.
    echo "acceptance-scheduling: teardown failed ($TEARDOWN); kept $ROOT $WROOT" >&2
    exit 1
  fi
  ours || { echo "not removing: $ROOT $WROOT" >&2; exit "$status"; }
  if [ ${#KEPT[@]} -eq 0 ]; then
    rm -rf "$ROOT" "$WROOT"
  else
    find "$ROOT" "$WROOT" -mindepth 1 -type d -empty -delete
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

for h in "${HARNESSES[@]}"; do
  run_line "$h" 1
  run_line "$h" 2
done

for entry in "${KEPT[@]}"; do echo "kept $entry"; done
if [ "$FAILS" -eq 0 ]; then
  echo "acceptance-scheduling: all lines passed (${HARNESSES[*]})"
else
  echo "acceptance-scheduling: $FAILS line(s) failed (${HARNESSES[*]})"
  exit 1
fi
