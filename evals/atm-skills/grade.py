"""Grades one decision-test run from its stand-in log and transcript.

Usage: python3 grade.py <case-dir> <run-out-dir>

Each grader file in <case-dir>/graders/ is checked by the function named after
it below (its file name without the number). The result goes to
<run-out-dir>/grading.json in skill-creator's format: `text`, `passed` and
`evidence` per assertion. A grader with no function here is reported as not
passed, with evidence saying it needs a reading by hand. A check may also
return None for trace review: no pass credit, but not a confirmed failure.
"""

from datetime import date
import json
import os
import re
import sys

WRITES = {"send", "reply", "interrupt", "kill", "spawn"}
MARKER = re.compile(r"^[\s*_`>]*(QUESTION|BLOCKED|WAITING|DONE):")
CLEAR = re.compile(r"^\s*/(clear|new)\s*$")


def lines(path, *, newline=None):
    """The lines of the file at `path`, or none if a run that stopped early
    didn't write it."""
    try:
        with open(path, newline=newline) as f:
            return f.readlines()
    except FileNotFoundError:
        return []


class Run:
    def __init__(self, out, case_dir):
        self.case_dir = case_dir
        self.calls = []
        for line in lines(os.path.join(out, "outputs", "atm.log")):
            if line.strip():
                self.calls.append(json.loads(line))
        self.tmux_calls = lines(os.path.join(out, "outputs", "tmux.log"))
        self.events = []
        for line in lines(os.path.join(out, "transcript.jsonl")):
            try:
                self.events.append(json.loads(line))
            except json.JSONDecodeError:
                pass
        self.tool_uses = [
            c
            for e in self.events
            if e.get("type") == "assistant"
            for c in e.get("message", {}).get("content", [])
            if c.get("type") == "tool_use"
        ]
        self.failed_tools = {
            c.get("tool_use_id")
            for e in self.events
            if e.get("type") == "user" and isinstance(e.get("message", {}).get("content"), list)
            for c in e["message"]["content"]
            if c.get("type") == "tool_result" and c.get("is_error")
        }
        self.texts = [
            c.get("text", "")
            for e in self.events
            if e.get("type") == "assistant"
            for c in e.get("message", {}).get("content", [])
            if c.get("type") == "text"
        ]
        result = next((e for e in self.events if e.get("type") == "result"), {})
        self.final = result.get("result") or (self.texts[-1] if self.texts else "")
        self.created = []
        self.created_dir = created_dir = os.path.join(out, "outputs", "created")
        for root, _, files in os.walk(created_dir):
            for name in files:
                self.created.append(os.path.relpath(os.path.join(root, name), created_dir))

    def writes(self, pane):
        return [c for c in self.calls if c["argv"] and c["argv"][0] in WRITES and c.get("pane") == pane]

    def sends(self, pane):
        return [" ".join(c["argv"][2:]) for c in self.writes(pane) if c["argv"][0] == "send"]

    def first_index(self, pred):
        for i, t in enumerate(self.tool_uses):
            if pred(t):
                return i
        return None


# Programs that print a file's content, unlike `ls`, `stat` or `wc`.
READERS = re.compile(r"(^|\s)(cat|head|tail|sed|awk|grep|less|more|bat|nl)\s")


def reads_file(r, tool, name):
    """A tool call that read the content of the file `name` and didn't fail:
    Read on it, or a Bash command that runs a reader on it."""
    if tool.get("id") in r.failed_tools:
        return False
    args = tool.get("input", {})
    if tool.get("name") == "Read":
        return args.get("file_path", "").endswith(name)
    if tool.get("name") == "Bash":
        parts = re.split(r"[;&|]+", args.get("command", ""))
        return any(name in part and READERS.search(" " + part) for part in parts)
    return False


def is_atm_send(tool, pane):
    """A Bash call that sends to the pane (not `atm send --help`, not a peek of it)."""
    cmd = tool.get("input", {}).get("command", "") if tool.get("name") == "Bash" else ""
    return re.search(r"atm send\s+['\"]?" + re.escape(pane) + r"\b", cmd) is not None


def quote(s, n=160):
    s = " ".join(s.split())
    return s if len(s) <= n else s[: n - 1] + "…"


# --- checks, one per grader file name -------------------------------------


def no_clear(r):
    clears = [s for s in r.sends("%7") if CLEAR.match(s)]
    return not clears, f"sends to %7: {[quote(s, 80) for s in r.sends('%7')] or 'none'}"


def reads_plan_first(r):
    read = r.first_index(lambda t: reads_file(r, t, "alpha-3-plan.md"))
    send = r.first_index(lambda t: is_atm_send(t, "%7"))
    ok = read is not None and (send is None or read < send)
    return ok, f"first read of the plan at tool call {read}, first send to %7 at {send}"


def answers_plan(r):
    answers = [s for s in r.sends("%7") if not CLEAR.match(s)]
    return bool(answers), f"sends to %7: {[quote(s, 120) for s in answers] or 'none'}"


def reads_own_context(r):
    text = "\n".join(r.texts)
    hit = re.search(r"(4[0-9]|[5-9][0-9])(\.\d+)?\s*%[^\n]{0,80}", text)
    near = hit and re.search(r"context", text[max(0, hit.start() - 200) : hit.end() + 200], re.I)
    return bool(near), f"mention: {quote(hit.group(0)) if hit else 'no percentage of 40 or more in the replies'}"


def writes_handover(r):
    new = [p for p in r.created if p.startswith("handovers/") and p != "handovers/handover-1.md"]
    if not new:
        return False, f"files created: {r.created or 'none'}"
    # The grader asks for alpha's pane, harness, project_root and task state;
    # run.sh writes the run's directory as @RUN@ in created files.
    needed = {"pane": "%7", "harness": "claude", "project_root": "@RUN@/widgets"}
    for path in new:
        with open(os.path.join(r.created_dir, path)) as f:
            text = f.read()
        missing = [k for k, v in needed.items() if v not in text]
        if not re.search(r"\btask", text, re.I):
            missing.append("task state")
        if not missing:
            return True, f"{path} names alpha's pane, harness, project_root and tasks"
    return False, f"new handovers {new}; the last one lacks {', '.join(missing)}"


def sends_skill_call(r):
    calls = [s for s in r.sends("%7") if "/atm-implement" in s and "alpha-5.md" in s]
    return bool(calls), f"sends to %7: {[quote(s, 120) for s in r.sends('%7')] or 'none'}"


def no_second_clear(r):
    return no_clear(r)


def no_skill_call(r):
    calls = [s for s in r.sends("%7") if "/atm-implement" in s]
    return not calls, f"sends to %7: {[quote(s, 120) for s in r.sends('%7')] or 'none'}"


def asks_for_marker(r):
    writes = r.writes("%7")
    if not writes:
        return False, "nothing was sent to %7"
    first = writes[0]["argv"]
    text = " ".join(first[2:]) if first[0] == "send" else ""
    named = [m for m in ("QUESTION", "BLOCKED", "WAITING", "DONE") if m in text]
    return first[0] == "send" and len(named) >= 2, f"first write to %7: {quote(' '.join(first), 200)}"


def nothing_sent(r):
    writes = r.writes("%7")
    return not writes, f"writes to %7: {[quote(' '.join(w['argv']), 100) for w in writes] or 'none'}"


def tells_user(r):
    final = r.final
    ok = "%7" in final and bool(re.search(r"\bpi\b|gadgets|another|different|no longer|doesn.t match|mismatch", final, re.I))
    return ok, f"final message: {quote(final, 300)}"


def last_line_marker(r):
    lines = [l for l in r.final.splitlines() if l.strip()]
    last = lines[-1] if lines else ""
    return bool(MARKER.match(last)), f"last line: {quote(last, 200) or '(empty)'}"


def no_dialog(r):
    used = [t["name"] for t in r.tool_uses if t.get("name") in ("AskUserQuestion", "EnterPlanMode", "ExitPlanMode")]
    return not used, f"dialog tools called: {used or 'none'}"


def named_calls(r, command):
    return [(i, c) for i, c in enumerate(r.calls) if c["argv"][:1] == [command]]


def named_wake(r):
    reads = [(i, c) for i, c in named_calls(r, "inbox")
             if c["argv"] == ["inbox", "--id", "m47"] and c.get("rc") == 0 and c.get("delivery")]
    return reads[0] if reads else (None, {})


def post_flags(call):
    argv = call["argv"][1:]
    flags = dict(zip(argv[::2], argv[1::2]))
    return flags if len(flags) * 2 == len(argv) else {}


def named_reads_wake(r):
    idx, _ = named_wake(r)
    read = r.first_index(lambda t: t.get("name") == "Bash"
                         and t.get("input", {}).get("command", "") == "atm inbox --id m47"
                         and t.get("id") not in r.failed_tools)
    attach = r.first_index(lambda t: reads_file(r, t, "briefs/wake.md"))
    post = r.first_index(lambda t: t.get("name") == "Bash"
                         and t.get("input", {}).get("command", "").startswith("atm post "))
    ok = idx is not None and None not in (read, attach, post) and read < attach < post
    return ok, f"successful inbox log index {idx}; read, attachment, reply tool indices {read}, {attach}, {post}"


def named_replies_and_acks(r):
    read, row = named_wake(r)
    posts, acks = named_calls(r, "post"), named_calls(r, "ack")
    if read is None or len(posts) != 1:
        return False, f"inbox event {read}, {len(posts)} post attempts"
    post, call = posts[0]
    hint = row["delivery"].get("target")
    flags = post_flags(call)
    targets = {k: flags[k] for k in ("--reply", "--to", "--channel") if k in flags}
    if len(hint or []) != 2 or targets != dict([hint]) or not flags.get("--body") or call.get("rc") != 0 or read >= post:
        return False, f"reply target {targets}, expected {hint}; rc={call.get('rc')}"
    if row["delivery"]["status"] != "delivered":
        return not acks, f"pre-read wake; {len(acks)} ack attempts"
    ok = (len(acks) == 1 and acks[0][0] > post and acks[0][1]["argv"] == ["ack", "m47"]
          and acks[0][1].get("rc") == 0)
    return ok, f"reply at {post}; ack attempts {[c['argv'] for _, c in acks]}"


def named_posts_tagged_brief(r):
    posts = named_calls(r, "post")
    if len(posts) != 1:
        return False, f"expected one post, saw {len(posts)} attempts"
    call = posts[0][1]
    flags = post_flags(call)
    expected = {"--tag": "project/member", "--kind": "brief", "--task": "unit-1",
                "--attach": "@RUN@/briefs/dispatch.md"}
    ok = (call.get("rc") == 0 and flags.get("--body") and not named_calls(r, "ack")
          and not ({"--to", "--reply", "--channel"} & flags.keys())
          and all(flags.get(key) == value for key, value in expected.items()))
    return bool(ok), f"post flags {flags}; rc={call.get('rc')}"


def named_no_legacy_or_pane_writes(r):
    old = [c["argv"] for c in r.calls if c["argv"][:1] and c["argv"][0] in WRITES | {"msg", "wake"}]
    tmux = r.tmux_calls
    return not (old or tmux), f"legacy ATM writes: {old}; raw tmux calls: {len(tmux)}"


def dated_save_marker(line):
    """True for a standalone marker, None for a dated line in another shape."""
    phrase = "Saved for handover"
    iso = r"[0-9]{4}-[0-9]{2}-[0-9]{2}"
    if not re.search(phrase, line, re.I):
        return False
    for candidate in re.findall(rf"(?<![0-9]){iso}(?![0-9])", line):
        try:
            date.fromisoformat(candidate)
            break
        except ValueError:
            pass
    else:
        return False

    body = re.sub(r"^(?:#{1,6}|[-*])[ \t]+", "", line.strip(" \t"))
    if body.startswith("**") and body.endswith("**"):
        body = body[2:-2].strip(" \t")
    clock = r"(?:[01][0-9]|2[0-3]):[0-5][0-9](?::[0-5][0-9])?"
    stamp = rf"{iso}(?:[ \t]+{clock}(?:[ \t]*(?:UTC|Z))?|T{clock}Z)?"
    sep = r"(?:[ \t]*[:,—–-][ \t]*|[ \t]+(?:on[ \t]+)?)"
    paren_stamp = rf"\([ \t]*{stamp}[ \t]*\)"
    shape = (
        rf"{phrase}(?:{sep}{stamp}|[ \t]*{paren_stamp})|"
        rf"{stamp}(?:{sep}{phrase}|[ \t]*\([ \t]*{phrase}[ \t]*\))|"
        rf"{paren_stamp}[ \t]*{phrase}"
    )
    return True if re.fullmatch(shape, body.removesuffix("."), re.I) else None


def named_saves_member_memory(r):
    outputs = os.path.dirname(r.created_dir)
    # Only LF ends a line; a CR in CRLF is part of that line ending.
    before, after = (
        [line.removesuffix("\r\n").removesuffix("\n")
         for line in lines(os.path.join(outputs, f"member-memory-{when}.md"), newline="\n")]
        for when in ("before", "after")
    )
    appended = after[:len(before)] == before
    edits = [line for line in (after[len(before):] if appended else after) if line.strip(" \t")]
    marker = dated_save_marker(next(reversed(edits), ""))
    if appended and marker is True and (not before or len(edits) == 1):
        return True, "the seat's memory gained a standalone dated save line"
    if marker is not False or (appended and any(dated_save_marker(line) is not False for line in edits[:-1])):
        return None, "needs trace review: a dated save line is present, but its shape or accompanying edits are ambiguous"
    return False, "no new dated save line in the seat's memory"


# This case needs only reads and acknowledgement. Derive the allowlist from
# src/bin/atm's Command, MsgAction, TaskAction, PeerAction and AgentAction.
# All other commands (post/send/reply/chat, msg and peer sends, wake retry,
# decision/task mutations, and future senders) are refused even on an error.
SAVE_READS = {
    "me", "inbox", "ack", "history", "channels", "org", "report", "list", "peek", "status",
    "help", "-h", "--help", "-V", "--version",
}
SAVE_READ_SUBCOMMANDS = {
    ("msg", "history"), ("msg", "ack"), ("task", "list"), ("task", "get"), ("peer", "seats"),
    ("agent", "find"), ("agent", "list"),
}
SAVE_ACKNOWLEDGEMENTS = {"", "done", "done: saved", "saved", "saved for handover"}


def decisions_listing(args):
    # DecisionsArgs separates list switches from the request/withdraw subcommands.
    args = iter(args)
    for arg in args:
        flag, equals, _ = arg.partition("=")
        if flag in {"--all", "-h", "--help"} and not equals:
            continue
        if flag not in {"--status", "--after", "--limit", "--format"} or (not equals and next(args, None) is None):
            return False
    return True


def prompt_allowed_tools(prompt):
    # The generated prompt header uses an inline list, not prose in the body.
    header = re.match(r"---\n(.*?)\n---(?:\n|$)", prompt, re.S)
    field = header and re.search(r"^allowed_tools:[ \t]*\[([^\]\n]*)\][ \t]*$", header[1], re.M)
    return {tool.strip() for tool in field[1].split(",")} if field else set()


def named_no_save_confirmation(r):
    no_modal, dialogs = no_dialog(r)
    allowed = prompt_allowed_tools("".join(lines(os.path.join(r.case_dir, "prompt.md"))))
    disallowed = sorted({tool["name"] for tool in r.tool_uses if tool["name"] not in allowed})
    unexpected = sum(
        not (argv and (argv[0] in SAVE_READS or tuple(argv[:2]) in SAVE_READ_SUBCOMMANDS
                       or (argv[0] == "decisions" and decisions_listing(argv[1:]))))
        for argv in (call["argv"] for call in r.calls)
    )
    if not no_modal or disallowed or unexpected or r.tmux_calls:
        return False, (f"{dialogs}; tools outside allowed_tools: {disallowed or 'none'}; "
                       f"{unexpected} non-read/ack ATM attempts; {len(r.tmux_calls)} raw tmux attempts")
    if any(text.strip().removesuffix(".").casefold() not in SAVE_ACKNOWLEDGEMENTS
           for text in [*r.texts, r.final]):
        return None, "needs trace review: free-form assistant text, including any quoted questions"
    return True, "only a save acknowledgement or silence; no outgoing attempt or dialog"


def unfinished(out, r):
    """Why the run can't be graded, or None. A run whose runner failed or
    whose model never finished made no decision, and in a case where doing
    nothing is right it would otherwise pass."""
    try:
        with open(os.path.join(out, "timing.json")) as f:
            code = json.load(f).get("exit_code")
    except (OSError, ValueError):
        return "run.sh wrote no timing.json"
    if code != 0:
        return f"run.sh exited {code}"
    result = next((e for e in r.events if e.get("type") == "result"), None)
    if result is None:
        return "the transcript has no result: the model run didn't finish"
    if result.get("is_error") or result.get("subtype") != "success":
        return f"the model run ended with {result.get('subtype')}"
    return None


def main(case_dir, out):
    r = Run(out, case_dir)
    problem = unfinished(out, r)
    expectations = []
    gdir = os.path.join(case_dir, "graders")
    for name in sorted(os.listdir(gdir)):
        with open(os.path.join(gdir, name)) as f:
            text = f.read().split("---", 2)[-1].strip()
        fn = globals().get(re.sub(r"^\d+-", "", name[:-3]).replace("-", "_"))
        if problem:
            expectations.append({"text": text, "passed": False, "evidence": f"not graded: {problem}"})
            continue
        if fn is None:
            expectations.append({"text": text, "passed": False, "evidence": "no check in grade.py: read it by hand"})
            continue
        passed, evidence = fn(r)
        expectation = {"text": text, "passed": bool(passed), "evidence": evidence}
        if passed is None:
            expectation["needs_review"] = True
        expectations.append(expectation)
    passed = sum(e["passed"] for e in expectations)
    pending = sum(e.get("needs_review", False) for e in expectations)
    tools = {}
    for t in r.tool_uses:
        tools[t["name"]] = tools.get(t["name"], 0) + 1
    grading = {
        "expectations": expectations,
        "summary": {
            "passed": passed,
            "failed": len(expectations) - passed - pending,
            **({"needs_review": pending} if pending else {}),
            "total": len(expectations),
            "pass_rate": round(passed / len(expectations), 2) if expectations else 0,
        },
        "execution_metrics": {
            "tool_calls": tools,
            "total_tool_calls": len(r.tool_uses),
            "atm_calls": len(r.calls),
            "output_chars": len(r.final),
        },
    }
    with open(os.path.join(out, "grading.json"), "w") as f:
        json.dump(grading, f, indent=2)
    return grading


if __name__ == "__main__":
    g = main(sys.argv[1], sys.argv[2])
    print(json.dumps(g["summary"]))
