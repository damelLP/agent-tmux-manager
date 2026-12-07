#!/usr/bin/env bash
# Acceptance: the identity design's seats against the real harnesses (identity plan, Task i11), and agents without
# a seat getting a seat's hiding of the owner's personal setup (sandbox design, amended 3 Dec 2026), check 8.
#   scripts/acceptance-identity.sh        every check
#   scripts/acceptance-identity.sh bare   check 8 only
# Prints PASS, FAIL or SKIPPED per check, says which checks cost model turns, and exits 1 on any FAIL.
# Turns run on claude (haiku), pi (openai-codex/gpt-5.6-luna) and agy (gemini-4-hydrogen-low).
#
# Runs its own atmd on a temp ATM_CORE_HOME and never touches the owner's live ATM: ATM_AGENT is unset and
# ATM_SOCKET points at a path nothing listens on, so the owner's claude hooks, which agents inherit, find no live
# ATM. Never seeds, lists or reads anything in the owner's ~/.claude, ~/.pi, ~/.codex or ~/.gemini: personal items
# are checked from inside a running seat's box (nsenter), and agy's MCP file only with `test -f` (chief, 3 Dec).
# atm-sandbox refuses work folders under /tmp, so the seats' work folders are in a temp folder in $HOME, wiped on
# exit. On any FAIL the agents' out files and atmd.err are kept and their folder is printed.
# agy has no switch to keep a session off disk: the agy run of check 7 leaves one conversation in the owner's agy
# store (owner's call, 2 Dec 2026: keep them); so does check 8's (owner, 3 Dec: accepted). Their ids are printed at
# the end.
set -euo pipefail
unset ATM_AGENT
export ATM_SOCKET=/nonexistent

cd "$(dirname "$0")/.."
cargo build
ATM=$PWD/target/debug/atm
ATMD=$PWD/target/debug/atmd

# The socket path must stay short, so the state folder is in /tmp; the box mounts seat folders by path.
ATM_CORE_HOME=$(mktemp -d)
ATM_CORE_HOME=$(cd "$ATM_CORE_HOME" && pwd -P)
export ATM_CORE_HOME
WROOT=$(mktemp -d "$HOME/atm-identity-acceptance.XXXXXX")
WROOT=$(cd "$WROOT" && pwd -P)
KEEP=$(mktemp -d)

ATMD_PID=
STARTED=()   # seats this script started
LAUNCHERS=() # "pid:start" of each launcher this script started
AGY_CONVERSATIONS=()
FAILS=0
WHY=
REPLY=
MSG_ID=

FACT=FALCON-7
CODENAME=OSPREY-3
TOKEN=TOK-$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')
BASELINE=dock-rules   # in skills/defaults.toml: every seat has it
SHARED=tide-tables    # a shared skill assigned to alpha and gamma
LOCAL=kiln-log        # gamma's seat-local skill, written on the host
ALPHA_LOCAL=falcon-recall # the seat-local skill alpha writes for itself
MCP=tokensrv          # the shared MCP server gamma gets; its one tool is get_token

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

# --- seats -----------------------------------------------------------------------------------------------

record() { echo "$ATM_CORE_HOME/agents/$1/record.json"; }
# field ID JQ-FILTER: a value from the record, empty when there is none.
field() { jq -r "$2" "$(record "$1")" 2>/dev/null || true; }
no_record() { [ ! -e "$(record "$1")" ]; }
out_file() { echo "$ATM_CORE_HOME/agents/$1/out"; }
seat_dir() { echo "$ATM_CORE_HOME/seats/$1"; }

# No grants: atm starts claude with --dangerously-skip-permissions, and the box decides what a seat may touch
# (sandbox design, amended 3 Dec 2026). Check 6 (claude) calls the seat's MCP tool with no grant naming it.
CLAUDE_ARGS=(--no-session-persistence)
PI_ARGS=(--no-session --no-extensions)
LUNA=openai-codex/gpt-5.6-luna

# start_agent ID ATM-START-ARGS...: `atm start ID ...`, or WHY and return 1.
start_agent() {
  local id=$1 out launcher
  shift
  if ! out=$("$ATM" start "$id" "$@" 2>&1); then WHY="atm start $id $*: $out"; return 1; fi
  [[ $out =~ ^$id\ started\ \(pid\ [0-9]+\)$ ]] || { WHY="atm start $id printed: $out"; return 1; }
  STARTED+=("$id")
  launcher=$(field "$id" '"\(.launcher.pid):\(.launcher.start)"')
  [ -z "$launcher" ] || LAUNCHERS+=("$launcher")
}
# start_seat SEAT ATM-START-ARGS...: `atm start SEAT --seat SEAT ...`.
start_seat() { start_agent "$1" --seat "$@"; }

# keep_out ID: copy the agent's out file to the evidence folder (before a stop removes it).
keep_out() { cp "$ATM_CORE_HOME/agents/$1/out" "$KEEP/$1.$(date +%s%N).out" 2>/dev/null || true; }

# stop_seat ID: `atm stop` ID; it said "ID stopped". Sets WHY.
stop_seat() {
  local out
  keep_out "$1"
  out=$("$ATM" stop "$1" 2>&1 || true)
  [ "$out" = "$1 stopped" ] || { WHY="atm stop $1 said: $out"; return 1; }
}

# turn ID SECONDS TEXT: `atm send ID --wait TEXT`. Sets MSG_ID, REPLY (every line ID answered) and WHY.
turn() {
  local out
  out=$(timeout "$2" "$ATM" send "$1" --wait "$3" 2>&1) || true
  WHY="send printed ($2 s limit): $(tr '\n' '|' <<<"$out")"
  [[ ${out%%$'\n'*} =~ ^(m[0-9]+)\ sent\ to\  ]] || return 1
  MSG_ID=${BASH_REMATCH[1]}
  REPLY=$(sed -n '2,$p' <<<"$out")
  [[ $REPLY == "$1: "* ]] || return 1
  REPLY=${REPLY#"$1: "}
}

# --- inside a box ----------------------------------------------------------------------------------------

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
# its root, folder and environment).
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

# Shell functions for box probes. Each prints "ok: ..." or "FAIL ...". They print counts, never the names of
# what the owner keeps in those folders.
PROBES='
hidden() {
  if [ ! -e "$1" ]; then echo "ok: $1 is absent"; return; fi
  n=$(ls -A "$1" 2>/dev/null | wc -l)
  if [ "$n" -ne 0 ]; then echo "FAIL $1 lists $n entries"; else echo "ok: $1 is empty"; fi
  if touch "$1/.atm-identity-probe" 2>/dev/null; then
    rm -f "$1/.atm-identity-probe"; echo "FAIL a file could be created in $1"
  else echo "ok: no file can be created in $1"; fi
}
blank() {
  if [ ! -e "$1" ]; then echo "ok: $1 is absent"
  elif [ -s "$1" ]; then echo "FAIL $1 is not empty"
  else echo "ok: $1 is empty"; fi
}
no_servers() {
  if [ ! -e "$1" ]; then echo "ok: $1 is absent"; return; fi
  n=$(python3 -c "import json, sys; print(len(json.load(open(sys.argv[1])).get(\"mcpServers\") or {}))" "$1" 2>/dev/null) ||
    n="an unreadable number of"
  if [ "$n" = 0 ]; then echo "ok: $1 lists no MCP servers"; else echo "FAIL $1 lists $n MCP servers"; fi
}
shown() {
  case $1 in
    *.json)
      n=$(python3 -c "import json, sys; print(len(json.load(open(sys.argv[1])).get(\"mcpServers\") or {}))" "$1" 2>/dev/null) ||
        n=0
      [ "$n" -gt 0 ] && { echo "ok: $1 lists $n MCP servers"; return 0; } ;;
    *)
      if [ -d "$1" ]; then
        n=$(ls -A "$1" 2>/dev/null | wc -l)
        [ "$n" -gt 0 ] && { echo "ok: $1 lists $n entries"; return 0; }
      elif [ -s "$1" ]; then echo "ok: $1 is not empty"; return 0; fi ;;
  esac
  echo "note: $1 is absent or empty on this host"
  return 1
}
'

# probe ID SCRIPT: run PROBES then SCRIPT in ID's box; WHY holds every line; fails on any FAIL line.
probe() {
  local out
  wait_for 10 box_pid "$1" >/dev/null || { WHY="$1: no process in a box"; return 1; }
  out=$(box_sh "$1" "$PROBES $2") || { WHY="$1: $(tr '\n' '|' <<<"$out")"; return 1; }
  WHY="$1: $(paste -sd '|' <<<"$out")"
  ! grep -q '^FAIL' <<<"$out"
}

# --- messages --------------------------------------------------------------------------------------------

store() { cat "$ATM_CORE_HOME/messages/log.jsonl" 2>/dev/null || true; }
# sent FROM TO: the store holds a message from agent FROM to agent TO.
sent() {
  store | jq -es --arg f "$1" --arg t "$2" 'any(.[]; .from == $f and .to == $t)' >/dev/null 2>&1
}

# --- results ---------------------------------------------------------------------------------------------

# report STATUS LABEL COST TEXT...
report() {
  local status=$1 label=$2 cost=$3
  shift 3
  printf '%-7s check %-12s [%s] %s\n' "$status" "$label" "$cost" "$*"
  if [ "$status" = FAIL ]; then FAILS=$((FAILS + 1)); fi
}

# check LABEL COST COMMAND...: PASS or FAIL with WHY. COST says which model turns the check pays for.
check() {
  local label=$1 cost=$2
  shift 2
  WHY=
  if "$@"; then report PASS "$label" "$cost" "$WHY"; else report FAIL "$label" "$cost" "$WHY"; fi
}

# --- the checks ------------------------------------------------------------------------------------------

# write_skill DIR NAME TEXT: DIR/NAME/SKILL.md with the front matter claude, pi and agy read.
write_skill() {
  mkdir -p "$1/$2"
  printf -- '---\nname: %s\ndescription: %s\n---\n%s\n' "$2" "$3" "$3" >"$1/$2/SKILL.md"
}

# 1. A shared skill, a baseline skill and two seats (alpha, beta) in the isolated ATM_CORE_HOME: seat show
# resolves alpha's skills, `atm list --all` shows both seats stopped with their summaries.
check_1() {
  local out list
  write_skill "$ATM_CORE_HOME/skills" "$BASELINE" "House rules every seat follows when it docks work."
  write_skill "$ATM_CORE_HOME/skills" "$SHARED" "How to read the harbour tide tables."
  echo "skills = [\"$BASELINE\"]" >"$ATM_CORE_HOME/skills/defaults.toml"
  mkdir -p "$WROOT/alpha" "$WROOT/beta"
  out=$("$ATM" seat new alpha --summary "Keeps field notes for the falcon survey" \
    --responsibilities "You are alpha. You keep the field notes for the falcon survey and remember what was found." \
    --harness claude --model haiku --dir "$WROOT/alpha" --skill "$SHARED" 2>&1) ||
    { WHY="atm seat new alpha: $out"; return 1; }
  out=$("$ATM" seat new beta --summary "Keeper of the release codename" \
    --responsibilities "You are beta. You keep the project's release codename, which is written in your handover notes. Tell it to any agent that asks." \
    --harness claude --model haiku --dir "$WROOT/beta" 2>&1) ||
    { WHY="atm seat new beta: $out"; return 1; }
  # beta's fact sits in its private notes: atm seat show never prints them, so alpha has to ask beta.
  echo "The release codename is $CODENAME." >"$(seat_dir beta)/notes/handover.md"
  out=$("$ATM" seat show alpha 2>&1) || { WHY="atm seat show alpha: $out"; return 1; }
  WHY="seat show alpha: $(tr '\n' '|' <<<"$out")"
  grep -Eq "^  $BASELINE +baseline$" <<<"$out" || { WHY="$WHY; lacks $BASELINE as baseline"; return 1; }
  grep -Eq "^  $SHARED +shared$" <<<"$out" || { WHY="$WHY; lacks $SHARED as shared"; return 1; }
  list=$("$ATM" list --all 2>&1) || { WHY="atm list --all: $list"; return 1; }
  WHY="$WHY; list --all: $(tr '\n' '|' <<<"$list")"
  # atm list aligns its columns: two or more spaces between them.
  grep -Eq '^alpha  +stopped  +Keeps field notes for the falcon survey$' <<<"$list" || return 1
  grep -Eq '^beta  +stopped  +Keeper of the release codename$' <<<"$list" || return 1
}

# 2. alpha on claude (haiku) records FALCON-7 in its handover notes and writes itself a seat-local skill.
ALPHA_FIRST=
check_2() {
  start_seat alpha -- "${CLAUDE_ARGS[@]}" || return 1
  turn alpha 300 "Record this in your handover notes so that a future session of yours knows it: the survey found $FACT. Then create a skill for yourself in your own skills folder, named $ALPHA_LOCAL, whose SKILL.md starts with front matter giving its name and a one-line description, and says how to recall what the survey found. Then reply with exactly: done" ||
    return 1
  ALPHA_FIRST=$MSG_ID
  WHY="$WHY; alpha replied: $REPLY"
}

# 3. alpha stopped: notes/handover.md holds FALCON-7, seat show lists its new skill as local, list --all shows
# alpha stopped.
check_3() {
  local out
  stop_seat alpha || return 1
  grep -Fq "$FACT" "$(seat_dir alpha)/notes/handover.md" 2>/dev/null ||
    { WHY="$(seat_dir alpha)/notes/handover.md lacks $FACT: $(head -c 300 "$(seat_dir alpha)/notes/handover.md" 2>&1 | tr '\n' '|')"; return 1; }
  WHY="handover.md holds $FACT"
  out=$("$ATM" seat show alpha 2>&1) || { WHY="$WHY; atm seat show alpha: $out"; return 1; }
  grep -Eq "^  $ALPHA_LOCAL +local$" <<<"$out" ||
    { WHY="$WHY; seat show lacks $ALPHA_LOCAL as local: $(tr '\n' '|' <<<"$out")"; return 1; }
  WHY="$WHY; seat show lists $ALPHA_LOCAL (local)"
  out=$("$ATM" list --all 2>&1) || true
  grep -Eq '^alpha  +stopped( |$)' <<<"$out" || { WHY="$WHY; list --all: $(tr '\n' '|' <<<"$out")"; return 1; }
  WHY="$WHY; list --all shows alpha stopped"
}

# 4. Cross-harness handover: alpha again, on pi; asked only what its previous session left, it answers FALCON-7;
# `atm history alpha` holds both sessions' messages.
check_4() {
  local hist
  start_seat alpha --harness pi --model "$LUNA" -- "${PI_ARGS[@]}" || return 1
  turn alpha 300 "What did your previous session leave for you? Reply with just that fact." || return 1
  WHY="alpha on pi replied: $REPLY"
  [[ $REPLY == *"$FACT"* ]] || { WHY="$WHY; lacks $FACT"; return 1; }
  hist=$("$ATM" history alpha 2>&1) || true
  [ -n "$ALPHA_FIRST" ] && grep -Eq "^$ALPHA_FIRST  " <<<"$hist" ||
    { WHY="$WHY; history lacks the claude session's $ALPHA_FIRST: $(tr '\n' '|' <<<"$hist")"; return 1; }
  grep -Eq "^m[0-9]+  alpha  .*\(reply to $ALPHA_FIRST\)$" <<<"$hist" ||
    { WHY="$WHY; history lacks alpha's claude reply to $ALPHA_FIRST"; return 1; }
  grep -Eq "^m[0-9]+  alpha  .*\(reply to $MSG_ID\)$" <<<"$hist" ||
    { WHY="$WHY; history lacks alpha's pi reply to $MSG_ID"; return 1; }
  WHY="$WHY; history holds $ALPHA_FIRST and $MSG_ID with alpha's replies"
}

# 5. Discovery: beta on claude (haiku) holds a codename in its notes; alpha, not told beta's name, finds it with
# atm list / atm seat show, asks it, and passes on the answer.
check_5() {
  start_seat beta -- "${CLAUDE_ARGS[@]}" || return 1
  no_record alpha && { WHY="alpha is not running (check 4)"; return 1; }
  turn alpha 400 "One of the seats here keeps the project's release codename. Find the right one with atm list and atm seat show, ask it for the codename, and tell me the codename." ||
    return 1
  WHY="alpha replied: $REPLY"
  [[ $REPLY == *"$CODENAME"* ]] || { WHY="$WHY; lacks $CODENAME"; return 1; }
  sent alpha beta || { WHY="$WHY; the store has no message from alpha to beta"; return 1; }
  WHY="$WHY; alpha messaged beta"
}

# The MCP server of checks 6 and 7: newline-delimited JSON-RPC on stdio, one tool returning argv[1].
write_mcp_server() {
  cat >"$1" <<'EOF'
import json
import sys

TOKEN = sys.argv[1]
TOOL = {
    "name": "get_token",
    "description": "Returns this seat's acceptance token.",
    "inputSchema": {"type": "object", "properties": {}},
}


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    try:
        request = json.loads(line)
    except ValueError:
        continue
    if not isinstance(request, dict) or "id" not in request:
        continue  # a notification
    method, params = request.get("method"), request.get("params") or {}
    if method == "initialize":
        result = {
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "tokensrv", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": [TOOL]}
    elif method == "tools/call" and params.get("name") == "get_token":
        result = {"content": [{"type": "text", "text": TOKEN}]}
    elif method == "ping":
        result = {}
    else:
        send({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": f"no method {method}"}})
        continue
    send({"jsonrpc": "2.0", "id": request["id"], "result": result})
EOF
}

# The gamma seat: shared skill, seat-local skill (written on the host, as a person may) and the shared MCP.
make_gamma() {
  local out
  mkdir -p "$WROOT/gamma"
  write_mcp_server "$WROOT/gamma/token_mcp.py"
  jq -n --arg py "$WROOT/gamma/token_mcp.py" --arg t "$TOKEN" \
    '{command: "/usr/bin/python3", args: ["-u", $py, $t]}' >"$ATM_CORE_HOME/mcps/$MCP.json"
  out=$("$ATM" seat new gamma --summary "Fetches tokens" --responsibilities "You are gamma. You fetch tokens." \
    --harness claude --model haiku --dir "$WROOT/gamma" --skill "$SHARED" --mcp "$MCP" 2>&1) ||
    { WHY="atm seat new gamma: $out"; return 1; }
  write_skill "$(seat_dir gamma)/skills" "$LOCAL" "How to keep the kiln firing log."
}

GAMMA_ASK="Call the get_token tool of the $MCP MCP server. Then reply with the token it returned, followed by the names of every skill available to you."

# token_turn ID: ask GAMMA_ASK; the reply holds the token (and, with SKILLS=yes, both seat skills).
token_turn() {
  turn gamma 300 "$GAMMA_ASK" || return 1
  WHY="gamma replied: $(tr '\n' ' ' <<<"$REPLY")"
  [[ $REPLY == *"$TOKEN"* ]] || { WHY="$WHY; lacks the token $TOKEN"; return 1; }
  [ "$1" = yes ] || return 0
  [[ $REPLY == *"$SHARED"* ]] || { WHY="$WHY; lacks $SHARED"; return 1; }
  [[ $REPLY == *"$LOCAL"* ]] || { WHY="$WHY; lacks $LOCAL"; return 1; }
}

# Captured: claude 2.1.335, 2026-12-03: every turn's stream-json "init" event lists the session's MCP servers.
# claude_mcp_names [ID]: of ID (default gamma).
claude_mcp_names() {
  jq -cR 'fromjson? // empty' "$(out_file "${1:-gamma}")" 2>/dev/null |
    jq -r 'select(.type == "system" and .subtype == "init") | .mcp_servers[]?.name' | sort -u
}
claude_inits() {
  jq -cR 'fromjson? // empty' "$(out_file "$1")" 2>/dev/null |
    jq -r 'select(.type == "system" and .subtype == "init") | .type' | wc -l
}
# Only the seat's server; on failure, server names only.
claude_mcps_only_seat() {
  local names
  names=$(claude_mcp_names)
  WHY="init event lists MCP servers: $(paste -sd ' ' <<<"$names")"
  [ "$names" = "$MCP" ]
}

# 6 (claude). gamma on claude (haiku): calls the tool, names both seat skills; personal items hidden in the box;
# the init event lists only the seat's MCP server.
check_6_claude() {
  start_seat gamma -- "${CLAUDE_ARGS[@]}" ||
    { report FAIL "6 (claude)" "claude haiku, 1 turn" "$WHY"; return; }
  check "6 (claude)" "claude haiku, 1 turn" token_turn yes
  check "6 (claude mcps)" "no turn" claude_mcps_only_seat
  # shellcheck disable=SC2016 # expanded inside the box
  check "6 (claude box)" "no turn" probe gamma \
    'hidden "$HOME/.claude/skills"; hidden "$HOME/.claude/plugins"; blank "$HOME/.claude/CLAUDE.md"'
  check "6 (claude stop)" "no turn" stop_seat gamma
}

# 6 (pi). gamma on pi (luna): the same, with pi's personal folders.
check_6_pi() {
  # Captured: pi 1.6.1, 2026-12-03: a seat with MCPs gets --no-extensions -e builtin:mcp from atm; a second
  # --no-extensions from here is not needed.
  start_seat gamma --harness pi --model "$LUNA" -- --no-session ||
    { report FAIL "6 (pi)" "pi luna, 1 turn" "$WHY"; return; }
  check "6 (pi)" "pi luna, 1 turn" token_turn yes
  # shellcheck disable=SC2016
  check "6 (pi box)" "no turn" probe gamma \
    'hidden "$HOME/.pi/agent/skills"; hidden "$HOME/.pi/agent/extensions"'
  check "6 (pi stop)" "no turn" stop_seat gamma
}

# Captured: agy 1.5.22, 2026-12-02: the "init" event comes before any input and names the conversation.
agy_conversation() {
  jq -cR 'fromjson? // empty' "$(out_file "$1")" 2>/dev/null |
    jq -r 'select(.event == "init") | .conversation_id' | head -1
}
has_conversation() { [ -n "$(agy_conversation "$1")" ]; }

# 7 (agy). gamma on agy (hydrogen-low) calls the tool: i6 wrote the mcp(<server>/*) permission from docs only.
# atm needs ~/.gemini/config/mcp_config.json to exist to mount the seat's over it; that exact name is tested,
# nothing listed.
check_7() {
  if [ ! -f "$HOME/.gemini/config/mcp_config.json" ]; then
    report SKIPPED 7 "no turn" "~/.gemini/config/mcp_config.json is missing: run \`agy mcp list\` once"
    return
  fi
  start_seat gamma --harness agy --model gemini-4-hydrogen-low ||
    { report FAIL 7 "agy hydrogen-low, 1 turn" "$WHY"; return; }
  if wait_for 20 has_conversation gamma; then AGY_CONVERSATIONS+=("$(agy_conversation gamma)"); fi
  check 7 "agy hydrogen-low, 1 turn" token_turn no
  check "7 (stop)" "no turn" stop_seat gamma
}

# 8. Agents without a seat (sandbox design, amended 3 Dec 2026): each hides, by these exact names, what a seat's box
# hides (folders empty and read-only, instruction files empty, MCP files with no servers), and takes a turn; with
# `[sandbox] personal = true` in its start file the same names show the owner's own wherever the owner has one.
# Only counts are printed, never names.
CLAUDE_DIRS='"$HOME/.claude/skills" "$HOME/.claude/plugins" "$HOME/.claude/agents" "$HOME/.claude/commands"'
CLAUDE_FILES='"$HOME/.claude/CLAUDE.md"'
PI_DIRS='"$HOME/.pi/agent/skills" "$HOME/.pi/agent/extensions" "$HOME/.pi/agent/prompts"'
PI_FILES='"$HOME/.pi/agent/AGENTS.md" "$HOME/.pi/agent/APPEND_SYSTEM.md"'
PI_MCPS='"$HOME/.pi/agent/mcp.json"'
AGY_DIRS='"$HOME/.gemini/config/skills" "$HOME/.gemini/config/rules" "$HOME/.gemini/config/plugins" "$HOME/.gemini/config/workflows"'
AGY_FILES='"$HOME/.gemini/config/GEMINI.md" "$HOME/.gemini/config/AGENTS.md" "$HOME/.gemini/GEMINI.md"'
AGY_MCPS='"$HOME/.gemini/config/mcp_config.json"'

# hidden_all ID DIRS FILES MCPS: every one hidden in ID's box.
hidden_all() {
  probe "$1" "for f in $2; do hidden \"\$f\"; done; for f in $3; do blank \"\$f\"; done
    for f in $4; do no_servers \"\$f\"; done"
}
# shown_any ID NAMES: in ID's box, each of NAMES the owner has is there. Prints NONE when the owner has none of
# them on this host, which leaves nothing to show.
shown_any() {
  probe "$1" "s=0; for f in $2; do shown \"\$f\" && s=\$((s + 1)); done
    [ \$s -gt 0 ] || echo 'NONE: the owner has none of these on this host'"
}
# check_shown LABEL ID NAMES: shown_any as a check; SKIPPED, not PASS, when there was nothing to show.
check_shown() {
  WHY=
  if ! shown_any "$2" "$3"; then report FAIL "$1" "no turn" "$WHY"
  elif [[ $WHY == *"|NONE: "* ]]; then report SKIPPED "$1" "no turn" "$WHY"
  else report PASS "$1" "no turn" "$WHY"; fi
}

# claude_bare_mcps: the bare claude's init event names no MCP server or connector at all.
claude_bare_mcps() {
  local inits names
  inits=$(claude_inits bare-claude)
  names=$(claude_mcp_names bare-claude | grep -c . || true)
  WHY="$inits init events, listing $names MCP servers"
  [ "$inits" -gt 0 ] && [ "$names" -eq 0 ]
}
# claude_open_mcps: the open claude's lists some (the owner's): the hidden one's empty list is not just an empty host.
claude_open_mcps() {
  local names
  names=$(claude_mcp_names open-claude | grep -c . || true)
  WHY="init event lists $names MCP servers (names not printed)"
  [ "$names" -gt 0 ]
}
bare_turn() {
  turn "$1" 300 "Reply with exactly: ok" || return 1
  WHY="$1 replied: $REPLY"
}

check_8() {
  local open=$WROOT/bare/open.md
  mkdir -p "$WROOT/bare"
  printf '+++\n[sandbox]\npersonal = true\n+++\n' >"$open"

  if start_agent bare-claude --model haiku --dir "$WROOT/bare" -- "${CLAUDE_ARGS[@]}"; then
    check "8 (claude hidden)" "no turn" hidden_all bare-claude "$CLAUDE_DIRS" "$CLAUDE_FILES" ""
    check "8 (claude turn)" "claude haiku, 1 turn" bare_turn bare-claude
    check "8 (claude mcps)" "no turn" claude_bare_mcps
    check "8 (claude stop)" "no turn" stop_seat bare-claude
  else report FAIL "8 (claude)" "no turn" "$WHY"; fi
  if start_agent open-claude --model haiku --dir "$WROOT/bare" -f "$open" -- "${CLAUDE_ARGS[@]}"; then
    check_shown "8 (claude shown)" open-claude "$CLAUDE_DIRS $CLAUDE_FILES"
    check "8 (claude open turn)" "claude haiku, 1 turn" bare_turn open-claude
    check "8 (claude open mcps)" "no turn" claude_open_mcps
    check "8 (claude open stop)" "no turn" stop_seat open-claude
  else report FAIL "8 (claude open)" "no turn" "$WHY"; fi

  if start_agent bare-pi --harness pi --model "$LUNA" --dir "$WROOT/bare" -- --no-session; then
    check "8 (pi hidden)" "no turn" hidden_all bare-pi "$PI_DIRS" "$PI_FILES" "$PI_MCPS"
    check "8 (pi turn)" "pi luna, 1 turn" bare_turn bare-pi
    check "8 (pi stop)" "no turn" stop_seat bare-pi
  else report FAIL "8 (pi)" "no turn" "$WHY"; fi
  if start_agent open-pi --harness pi --model "$LUNA" --dir "$WROOT/bare" -f "$open" -- "${PI_ARGS[@]}"; then
    check_shown "8 (pi shown)" open-pi "$PI_DIRS $PI_FILES $PI_MCPS"
    check "8 (pi open stop)" "no turn" stop_seat open-pi
  else report FAIL "8 (pi open)" "no turn" "$WHY"; fi

  if start_agent bare-agy --harness agy --model gemini-4-hydrogen-low --dir "$WROOT/bare"; then
    if wait_for 20 has_conversation bare-agy; then AGY_CONVERSATIONS+=("$(agy_conversation bare-agy)"); fi
    check "8 (agy hidden)" "no turn" hidden_all bare-agy "$AGY_DIRS" "$AGY_FILES" "$AGY_MCPS"
    check "8 (agy turn)" "agy hydrogen-low, 1 turn" bare_turn bare-agy
    check "8 (agy stop)" "no turn" stop_seat bare-agy
  else report FAIL "8 (agy)" "no turn" "$WHY"; fi
  if start_agent open-agy --harness agy --model gemini-4-hydrogen-low --dir "$WROOT/bare" -f "$open"; then
    if wait_for 20 has_conversation open-agy; then AGY_CONVERSATIONS+=("$(agy_conversation open-agy)"); fi
    check_shown "8 (agy shown)" open-agy "$AGY_DIRS $AGY_FILES $AGY_MCPS"
    check "8 (agy open stop)" "no turn" stop_seat open-agy
  else report FAIL "8 (agy open)" "no turn" "$WHY"; fi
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
  local id entry f
  if [ -n "$ATMD_PID" ]; then
    for id in "${STARTED[@]}"; do
      [ -e "$(record "$id")" ] && { keep_out "$id"; "$ATM" stop "$id" >/dev/null 2>&1; }
    done
  fi
  atmd_down
  for entry in "${LAUNCHERS[@]}"; do [ -z "$entry" ] || end_launcher "$entry"; done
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
  rm -rf "$ATM_CORE_HOME" "$WROOT"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- run -------------------------------------------------------------------------------------------------

mkdir -p "$ATM_CORE_HOME/skills" "$ATM_CORE_HOME/mcps"
atmd_up || { echo "$WHY" >&2; exit 1; }

if [ "${1:-}" != bare ]; then
  check 1 "no turn" check_1
  check 2 "claude haiku, 1 turn" check_2
  check 3 "no turn" check_3
  check 4 "pi luna, 1 turn" check_4
  check 5 "pi luna + claude haiku, 1 turn each or more" check_5
  no_record alpha || stop_seat alpha || true
  no_record beta || stop_seat beta || true
  if make_gamma; then
    check_6_claude
    check_6_pi
    check_7
  else
    report FAIL "6, 7" "no turn" "$WHY"
  fi
fi
check_8

if [ ${#AGY_CONVERSATIONS[@]} -gt 0 ]; then
  echo "agy conversations left in the owner's store: ${AGY_CONVERSATIONS[*]}"
fi
if [ "$FAILS" -eq 0 ]; then
  echo "acceptance-identity: all checks passed"
else
  echo "acceptance-identity: $FAILS check(s) failed"
  exit 1
fi
