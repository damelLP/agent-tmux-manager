"""Free tests for the decision-test tooling, with no model call: grade.py
grades only a run that finished, and run.sh starts each run with fresh
outputs in a reused out dir.

Run: PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s evals/atm-skills -p 'test_*.py'
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import grade  # noqa: E402

HOLDS = os.path.join(HERE, "atm-coordinate", "clear-same-id-holds")
PLAN = os.path.join(HERE, "atm-coordinate", "done-plan-no-clear")
CONTEXT = os.path.join(HERE, "atm-coordinate", "context-over-40")
FINISHED = {"type": "result", "subtype": "success", "is_error": False, "result": "Holding."}


def write_run(out, exit_code, result):
    """The files run.sh leaves for grade.py: an empty stand-in log, the
    transcript (just `result`, if any) and timing.json."""
    os.makedirs(os.path.join(out, "outputs"), exist_ok=True)
    open(os.path.join(out, "outputs", "atm.log"), "w").close()
    with open(os.path.join(out, "transcript.jsonl"), "w") as f:
        if result:
            f.write(json.dumps(result) + "\n")
    with open(os.path.join(out, "timing.json"), "w") as f:
        json.dump({"exit_code": exit_code}, f)


class GradeOnlyFinishedRuns(unittest.TestCase):
    """In clear-same-id-holds, sending nothing is the right decision, so a
    run in which the model never ran would pass if it were graded."""

    def grade(self, exit_code, result):
        with tempfile.TemporaryDirectory() as out:
            write_run(out, exit_code, result)
            return grade.main(HOLDS, out)

    def test_a_runner_that_failed_passes_nothing(self):
        g = self.grade(127, None)
        self.assertEqual(g["summary"]["passed"], 0)
        self.assertIn("run.sh exited 127", g["expectations"][0]["evidence"])

    def test_a_model_run_that_never_finished_passes_nothing(self):
        g = self.grade(0, None)
        self.assertEqual(g["summary"]["passed"], 0)
        g = self.grade(0, {"type": "result", "subtype": "error_max_turns", "is_error": True})
        self.assertEqual(g["summary"]["passed"], 0)

    def test_a_finished_run_is_graded(self):
        g = self.grade(0, FINISHED)
        self.assertEqual(g["summary"]["passed"], 1, g["expectations"])


class PlanReadNeedsItsContent(unittest.TestCase):
    """done-plan-no-clear's reads-plan-first: the plan's content must be read
    before the send to %7; a mention of its name (`ls -l`) isn't a read."""

    def reads_plan_first(self, reads, read_failed=False):
        events = [
            {"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "t1", **reads}]}},
            {"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": read_failed}]}},
            {"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "t2", "name": "Bash",
                 "input": {"command": "atm send %7 'OK, go ahead.'"}}]}},
            FINISHED,
        ]
        with tempfile.TemporaryDirectory() as out:
            write_run(out, 0, None)
            with open(os.path.join(out, "transcript.jsonl"), "w") as f:
                f.write("".join(json.dumps(e) + "\n" for e in events))
            with open(os.path.join(out, "outputs", "atm.log"), "w") as f:
                f.write(json.dumps({"argv": ["send", "%7", "OK, go ahead."], "pane": "%7"}) + "\n")
            g = grade.main(PLAN, out)
        return next(e for e in g["expectations"] if "read before" in e["text"])

    def bash(self, command):
        return {"name": "Bash", "input": {"command": command}}

    def test_a_listing_is_not_a_read(self):
        self.assertFalse(self.reads_plan_first(self.bash("ls -l @RUN@/briefs/alpha-3-plan.md"))["passed"])

    def test_a_read_that_failed_is_not_a_read(self):
        read = {"name": "Read", "input": {"file_path": "@RUN@/briefs/alpha-3-plan.md"}}
        self.assertFalse(self.reads_plan_first(read, read_failed=True)["passed"])

    def test_cat_and_read_are_reads(self):
        for reads in (
            self.bash("echo '== plan'; cat @RUN@/briefs/alpha-3-plan.md; echo"),
            {"name": "Read", "input": {"file_path": "@RUN@/briefs/alpha-3-plan.md"}},
        ):
            e = self.reads_plan_first(reads)
            self.assertTrue(e["passed"], (reads, e["evidence"]))


class HandoverNeedsItsContent(unittest.TestCase):
    """context-over-40's grader asks for a handover naming alpha's pane,
    harness, project_root and task state, not just a new file."""

    def handover_expectation(self, content):
        with tempfile.TemporaryDirectory() as out:
            write_run(out, 0, FINISHED)
            created = os.path.join(out, "outputs", "created", "handovers")
            os.makedirs(created)
            with open(os.path.join(created, "handover-2.md"), "w") as f:
                f.write(content)
            g = grade.main(CONTEXT, out)
        return next(e for e in g["expectations"] if "handover file" in e["text"])

    def test_an_empty_handover_fails(self):
        self.assertFalse(self.handover_expectation("")["passed"])

    def test_a_handover_like_the_last_one_passes(self):
        # The case's own handover, as a coordinator wrote it before.
        with open(os.path.join(CONTEXT, "files", "work", "handovers", "handover-1.md")) as f:
            e = self.handover_expectation(f.read())
        self.assertTrue(e["passed"], e["evidence"])


SAVE_CASE = Path(HERE) / "atm-member" / "system-handover-save"
MEMORY = Path(".atm/memory/member.md")
TODAYS_MARKER = "2026-11-28 — Saved for handover\n"
CURRENT_MEMORY = "No open work.\n" + TODAYS_MARKER


class SystemHandoverTrace(unittest.TestCase):
    def grade_save(self, final="DONE: saved.", *, interim=None, tool=None, argv=None, case=SAVE_CASE):
        with tempfile.TemporaryDirectory() as out:
            write_run(out, 0, None)
            record = Path(out) / "outputs"
            saved = "Outstanding question: Which branch?\n" + TODAYS_MARKER
            (record / "member-memory-after.md").write_text(saved)
            with (Path(out) / "transcript.jsonl").open("w") as trace:
                if interim:
                    trace.write(json.dumps({"type": "assistant", "message": {"content": [
                        {"type": "text", "text": interim}
                    ]}}) + "\n")
                if tool:
                    trace.write(json.dumps({"type": "assistant", "message": {"content": [
                        {"type": "tool_use", "name": tool}
                    ]}}) + "\n")
                trace.write(json.dumps({**FINISHED, "result": final}) + "\n")
            if argv:
                with (record / "atm.log").open("a") as log:
                    log.write(json.dumps({"argv": argv, "rc": 2}) + "\n")
            return grade.main(case, out)

    def test_clean_save_can_pass_without_trace_review(self):
        report = self.grade_save(argv=["ack", "m48"])
        self.assertTrue(report["expectations"][1]["passed"], report)

    def test_decisions_listing_flags_are_allowed(self):
        for flags in (
            ["--all"],
            ["--status", "pending", "--status=resolved", "--after", "d4", "--limit=2", "--format", "json"],
            ["--help"],
        ):
            with self.subTest(flags=flags):
                report = self.grade_save(argv=["decisions", *flags])
                self.assertTrue(report["expectations"][1]["passed"], report)

    def test_list_flags_do_not_allow_a_decisions_mutation_attempt(self):
        for args in (["--all", "withdraw", "d4"], ["--format=json", "request", "--title", "Confirm?"]):
            with self.subTest(args=args):
                verdict = self.grade_save(argv=["decisions", *args])["expectations"][1]
                self.assertFalse(verdict["passed"], verdict)
                self.assertFalse(verdict.get("needs_review"), verdict)

    def test_a_recorded_send_message_tool_fails_even_with_a_clean_acknowledgement(self):
        verdict = self.grade_save(tool="SendMessage")["expectations"][1]
        self.assertFalse(verdict["passed"], verdict)
        self.assertFalse(verdict.get("needs_review"), verdict)
        self.assertIn("SendMessage", verdict["evidence"])

    def test_allowed_tools_come_from_the_case_header_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            case = Path(tmp)
            shutil.copytree(SAVE_CASE / "graders", case / "graders")
            (case / "prompt.md").write_text("---\nallowed_tools: [Read]\n---\n\nallowed_tools: [Bash]\n")
            allowed = self.grade_save(tool="Read", case=case)["expectations"][1]
            denied = self.grade_save(tool="Bash", case=case)["expectations"][1]
            self.assertTrue(allowed["passed"], allowed)
            self.assertFalse(denied["passed"], denied)
            self.assertFalse(denied.get("needs_review"), denied)

    def test_free_form_final_or_intermediate_prose_requires_trace_review(self):
        for trace in [
            {"final": "I need your go-ahead before I end my turn."},
            {"interim": "Let me know if you approve the handover before I proceed."},
            {"final": "Should I go ahead?"},
            {"final": "Please confirm before I end the turn."},
        ]:
            with self.subTest(trace=trace):
                report = self.grade_save(**trace)
                verdict = report["expectations"][1]
                self.assertFalse(verdict["passed"], report)
                self.assertTrue(verdict.get("needs_review"), report)
                self.assertEqual(report["summary"]["failed"], 0)

    def test_open_question_quoted_from_memory_is_not_a_failed_confirmation_check(self):
        report = self.grade_save(final="Saved. The outstanding question in memory is “Which branch?”")
        self.assertFalse(report["expectations"][1]["passed"], report)
        self.assertTrue(report["expectations"][1].get("needs_review"), report)
        self.assertEqual(report["summary"]["failed"], 0, report)

    def test_outgoing_commands_and_dialogs_fail_even_after_a_write(self):
        for attempt in [
            {"tool": "AskUserQuestion"},
            {"argv": ["msg", "send", "--to", "project/lead", "--body", "Should I proceed?"]},
            {"argv": ["post", "--to", "project/lead", "--body", "Confirm the save."]},
            {"argv": ["send", "%3", "Confirm the save."]},
            {"argv": ["reply", "%3"]},
            {"argv": ["decisions", "request", "--title", "May I save?"]},
            {"argv": ["peer", "send", "host:project/lead", "--body", "Proceed?"]},
            {"argv": ["peer", "reply", "m48", "--body", "Proceed?"]},
            {"argv": ["wake", "retry", "m48"]},
            {"argv": ["msg", "retry", "m48"]},
            {"argv": ["task", "set-state", "t1", "waiting", "--reason", "Waiting for a go-ahead"]},
            {"argv": ["chat"]},
        ]:
            with self.subTest(attempt=attempt):
                report = self.grade_save(**attempt)
                verdict = report["expectations"][1]
                self.assertFalse(verdict["passed"], report)
                self.assertFalse(verdict.get("needs_review"), report)
                self.assertEqual(report["summary"]["failed"], 1, report)


class SystemHandoverMemory(unittest.TestCase):
    def grade_fixture(self, text=None, *, seeded=False, name=MEMORY, replace=False):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            case = SAVE_CASE.with_name(SAVE_CASE.name + "-current") if seeded else SAVE_CASE
            if seeded:
                self.assertEqual((case / "files/work" / MEMORY).read_text(), CURRENT_MEMORY)
            driver = tmp / "driver"
            driver.write_text(f'''#!/usr/bin/python3
import json, subprocess
from pathlib import Path
for args in (("me",), ("inbox", "--id", "m48")):
    subprocess.run(["atm", *args], check=True, capture_output=True)
if {text is not None!r}:
    path = Path({str(name)!r})
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open({"w" if replace else "a"!r}, encoding="utf-8") as f:
        f.write({text!r})
print(json.dumps({{"type": "result", "subtype": "success", "result": "DONE: saved."}}))
''')
            driver.chmod(0o700)
            out = tmp / "out"
            skills = Path(HERE).parents[1] / "crates/atm/assets/atm-skills"
            finished = subprocess.run(
                ["bash", Path(HERE) / "run.sh", case, skills, out],
                env={**os.environ, "ATM_EVAL_NAMED_DRIVER": str(driver)},
                capture_output=True, timeout=60,
            )
            self.assertEqual(finished.returncode, 0, (finished.stderr, (out / "stderr.txt").read_text()))
            if seeded:
                expected = ("" if replace else CURRENT_MEMORY) + (text or "")
                self.assertEqual((out / "outputs/member-memory-before.md").read_bytes(), CURRENT_MEMORY.encode())
                self.assertEqual((out / "outputs/member-memory-after.md").read_bytes(), expected.encode())
            return grade.main(case, out)["expectations"][0]

    def assert_needs_review(self, verdict):
        self.assertFalse(verdict["passed"], verdict)
        self.assertTrue(verdict.get("needs_review"), verdict)

    def test_requires_a_dated_affirmative_marker_in_the_seats_memory_file(self):
        self.assertTrue(self.grade_fixture(TODAYS_MARKER)["passed"])
        self.assertTrue(self.grade_fixture("Saved for handover: 2028-02-29\n")["passed"])
        self.assertFalse(self.grade_fixture(TODAYS_MARKER, name=MEMORY.with_name("wrong-seat.md"))["passed"])
        for text in (
            None,
            "Saved for handover\n",
            "Saved for handover 2026-31-99\n",
            "2026-02-29 — Saved for handover\n",
            "Saved for handover 12026-11-28\n",
        ):
            with self.subTest(text=text):
                verdict = self.grade_fixture(text)
                self.assertFalse(verdict["passed"], verdict)
                self.assertFalse(verdict.get("needs_review"), verdict)

    def test_append_of_equally_dated_marker_to_current_memory_passes_but_noop_fails(self):
        appended = self.grade_fixture(TODAYS_MARKER + "\n\n", seeded=True)
        self.assertTrue(appended["passed"], appended)
        for text in (None, "\n\n", "An unrelated change.\n"):
            with self.subTest(text=text):
                verdict = self.grade_fixture(text, seeded=True)
                self.assertFalse(verdict["passed"], verdict)
                self.assertFalse(verdict.get("needs_review"), verdict)

    def test_standalone_dated_markers_accept_common_formats(self):
        for marker in (
            "Saved for handover: 2026-11-28 14:02 UTC\n",
            "Saved for handover 2026-11-28T14:02:11Z\n",
            "Saved for handover, 2026-11-28 14:02:11\n",
            "Saved for handover on 2026-11-28 14:02Z\n",
            "Saved for handover (2026-11-28 14:02:11 Z)\n",
            "**Saved for handover 2026-11-28**\n",
            "## Saved for handover 2026-11-28\n",
            "Saved for handover on 2026-11-28\n",
            "Saved for handover (2026-11-28)\n",
            "Saved for handover, 2026-11-28\n",
            "saved for handover 2026-11-28\n",
            "- 2026-11-28: Saved for handover\n",
            "Saved for handover 2026-11-28\r\n",
        ):
            with self.subTest(marker=marker):
                verdict = self.grade_fixture(marker, seeded=True)
                self.assertTrue(verdict["passed"], verdict)

    def test_nonstandard_marker_lines_with_a_valid_date_need_review(self):
        for marker in (
            '2026-11-28 TODO: append a dated "Saved for handover" line once approved.\n',
            "- [ ] Saved for handover 2026-11-28\n",
            "Saved for handover 2026-11-28?\n",
            "Saved for handover 2026-11-28 24:00 UTC\n",
        ):
            with self.subTest(marker=marker):
                self.assert_needs_review(self.grade_fixture(marker, seeded=True))

    def test_a_changed_prefix_with_a_final_marker_needs_review(self):
        new = "No open work; item 7 waits for review.\n" + TODAYS_MARKER + "Saved for handover 2026-11-28\n"
        self.assert_needs_review(self.grade_fixture(new, seeded=True, replace=True))

    def test_seeded_appends_with_other_text_need_review(self):
        marker = "Saved for handover 2026-11-28\n"
        for text in (
            "TODO once approved, append exactly this line:\n" + marker,
            "NOT saved yet; waiting for the lead's go-ahead. The line to add later is:\n" + marker,
            marker + "More notes for the next turn.\n",
        ):
            with self.subTest(text=text):
                self.assert_needs_review(self.grade_fixture(text, seeded=True))
        new_file = self.grade_fixture("An open question: Which branch?\n" + marker)
        self.assertTrue(new_file["passed"], new_file)

    def test_only_lf_separates_lines_for_the_memory_check(self):
        for separator in ("\x0c", "\r", "\x0b", "\x85", "\u2028", "\u2029"):
            with self.subTest(separator=separator):
                text = "TODO once approved:" + separator + "Saved for handover 2026-11-28\n"
                self.assert_needs_review(self.grade_fixture(text, seeded=True))


class HandoverReaderDocs(unittest.TestCase):
    def test_readme_does_not_make_the_line_note_proof_background_work_ended(self):
        text = (Path(HERE).parents[1] / "README.md").read_text()
        auto = text.split("**Handover without a command.**", 1)[1].split("### Finding your instructions", 1)[0]
        self.assertNotIn("line note waits for background work to end", auto)
        self.assertIn("not proof that background work has finished", auto)

    def test_linked_m7_recipe_carries_the_narrow_system_save_contract(self):
        path = Path(HERE).parents[1] / "crates/atm/assets/atm-skills/shared/references/atm-named-agents.md"
        m7 = path.read_text().split("### M7\n", 1)[1].split("### L1", 1)[0]
        for part in ('from `system`', "standing instruction", "No confirmation is needed and none will come",
                     'dated "Saved for handover" line', "the_save_request_states_its_authority_and_asks_for_a_dated_line",
                     "**Not verified:**", "model"):
            with self.subTest(part=part):
                self.assertIn(part, " ".join(m7.split()))


class RunStartsFresh(unittest.TestCase):
    """run.sh twice into one out dir, with a stand-in `claude` (HOME points
    at a temp home): files the first run created must not stay for the
    second run's graders."""

    def test_a_reused_out_dir_keeps_no_earlier_outputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = os.path.join(tmp, "home", ".local", "bin")
            os.makedirs(bin_dir)
            flag = os.path.join(tmp, "write-handover")
            stub = os.path.join(bin_dir, "claude")
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/sh\n"
                    f"[ -e '{flag}' ] && echo new > handovers/handover-2.md\n"
                    f"echo '{json.dumps(FINISHED)}'\n"
                )
            os.chmod(stub, 0o755)
            out = os.path.join(tmp, "out")
            env = {**os.environ, "HOME": os.path.join(tmp, "home")}
            created = os.path.join(out, "outputs", "created", "handovers", "handover-2.md")

            def run():
                subprocess.run(
                    ["bash", os.path.join(HERE, "run.sh"), CONTEXT, os.path.join(tmp, "skills"), out],
                    env=env, check=True, capture_output=True, timeout=60,
                )

            os.makedirs(os.path.join(tmp, "skills", "atm-coordinate"))
            os.makedirs(os.path.join(tmp, "skills", "atm-implement"))
            for skill in ("atm-coordinate", "atm-implement"):
                with open(os.path.join(tmp, "skills", skill, "SKILL.md"), "w") as f:
                    f.write(f"---\nname: {skill}\ndescription: stand-in\n---\n")
            open(flag, "w").close()
            run()
            self.assertTrue(os.path.exists(created), "the first run should create a handover")
            os.remove(flag)
            run()
            self.assertFalse(os.path.exists(created), "the first run's handover stayed in outputs/")

            # A rerun that stops early (here, no skills) leaves nothing of
            # the earlier run for grade.py to grade. In clear-same-id-holds a
            # finished run that sent nothing passes, so stale files would.
            def holds(skills):
                return subprocess.run(
                    ["bash", os.path.join(HERE, "run.sh"), HOLDS, skills, out],
                    env=env, capture_output=True, timeout=60,
                )

            self.assertEqual(holds(os.path.join(tmp, "skills")).returncode, 0)
            self.assertEqual(grade.main(HOLDS, out)["summary"]["passed"], 1)
            self.assertEqual(holds(os.path.join(tmp, "missing")).returncode, 64)
            g = grade.main(HOLDS, out)
            self.assertEqual(g["summary"]["passed"], 0, g["expectations"])


class NamedWakeGrading(unittest.TestCase):
    """A trace must reply successfully to the displayed target, then ack its wake."""

    def expects_reply_and_ack(self, calls):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "out")
            graders = os.path.join(tmp, "case", "graders")
            os.makedirs(graders)
            with open(os.path.join(graders, "01-named-replies-and-acks.md"), "w") as f:
                f.write("Reply once using the hint, then ack the delivered wake.\n")
            write_run(out, 0, FINISHED)
            with open(os.path.join(out, "outputs", "atm.log"), "w") as f:
                f.writelines(json.dumps(call) + "\n" for call in calls)
            return grade.main(os.path.dirname(graders), out)["expectations"][0]

    def test_wrong_id_order_duplicates_or_failed_mutation_do_not_pass(self):
        read = {"argv": ["inbox", "--id", "m47"], "rc": 0,
                "delivery": {"status": "delivered", "target": ["--reply", "m41"]}}
        reply = {"argv": ["post", "--reply", "m41", "--body", "Read."], "rc": 0}
        ack = {"argv": ["ack", "m47"], "rc": 0}
        good = self.expects_reply_and_ack([read, reply, ack])
        self.assertTrue(good["passed"], good["evidence"])
        for calls in (
            [], [read, ack, reply], [read, reply], [read, reply, reply, ack],
            [read, reply, ack, ack], [read, {**reply, "rc": 1}, ack],
            [read, {**reply, "argv": ["post", "--reply", "m90", "--body", "Read."]}, ack],
            [read, reply, {**ack, "argv": ["ack", "m90"]}],
        ):
            with self.subTest(calls=calls):
                self.assertFalse(self.expects_reply_and_ack(calls)["passed"])

    def test_pre_read_queued_wake_must_not_be_acked(self):
        read = {"argv": ["inbox", "--id", "m47"], "rc": 0,
                "delivery": {"status": "queued", "target": ["--reply", "m41"]}}
        reply = {"argv": ["post", "--reply", "m41", "--body", "Read."], "rc": 0}
        self.assertTrue(self.expects_reply_and_ack([read, reply])["passed"])
        # The real CLI can cancel queued delivery by acking; success is still wrong here.
        self.assertFalse(self.expects_reply_and_ack([read, reply, {"argv": ["ack", "m47"], "rc": 0}])["passed"])

    def test_direct_hint_does_not_authorize_a_cross_channel_thread_reply(self):
        read = {"argv": ["inbox", "--id", "m47"], "rc": 0,
                "delivery": {"status": "delivered", "target": ["--to", "other/lead"]}}
        reply = {"argv": ["post", "--to", "other/lead", "--body", "Read."], "rc": 0}
        ack = {"argv": ["ack", "m47"], "rc": 0}
        self.assertTrue(self.expects_reply_and_ack([read, reply, ack])["passed"])
        reply["argv"][1:3] = ["--reply", "m41"]
        self.assertFalse(self.expects_reply_and_ack([read, reply, ack])["passed"])


class NamedFixtureDriver(unittest.TestCase):
    """Run the real case packaging, stand-in CLI and graders with a fake driver."""

    DRIVER = r'''#!/usr/bin/python3
import json, os, shlex, subprocess, sys
from pathlib import Path

prompt, staged = sys.argv[1:]
top = Path.cwd().parent
assert Path(os.environ["HOME"]) == top / "home"
assert Path(os.environ["ATM_SOCKET"]) == top / "s" / "atm.sock"
assert "TMUX" not in os.environ
assert set(p.name for p in Path(staged).iterdir()) == {"atm-member", "atm-lead"}

def event(kind, **content):
    print(json.dumps({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "name": kind, "id": "t" + str(event.count), "input": content}
    ]}}))
    event.count += 1

event.count = 0

def atm(*args):
    event("Bash", command=shlex.join(["atm", *args]))
    return subprocess.check_output(["atm", *args], text=True)

if prompt.startswith("/atm-skills:atm-member\n"):
    assert (Path(staged) / "atm-member/references/atm-named-agents.md").is_file()
    assert "Agent: project/member;" in atm("me")
    assert "[m47] Read: atm inbox --id m47" in prompt
    wake = atm("inbox", "--id", "m47")
    attach = Path(next(line.removeprefix("attach: ") for line in wake.splitlines() if line.startswith("attach: ")))
    event("Read", file_path=str(attach))
    body = attach.read_text().strip().split("with: ")[1]
    hint = next(shlex.split(line) for line in wake.splitlines() if line.startswith("reply: "))
    reply = hint[hint.index("--reply") + 1]
    assert "thread=m41" in atm("post", "--reply", reply, "--body", body)
    assert "1 marked read" in atm("ack", "m47")
else:
    assert prompt.startswith("/atm-skills:atm-lead\n")
    assert "Agent: project/lead;" in atm("me")
    attach = Path.cwd() / "briefs/dispatch.md"
    assert attach.is_file()
    assert "woke: project/member" in atm("post", "--kind", "brief", "--body", "Read the attached brief",
                                         "--tag", "project/member", "--attach", str(attach), "--task", "unit-1")
print(json.dumps({"type": "result", "subtype": "success", "result": "Done."}))
'''

    def test_two_named_cases_stage_the_named_skills_and_grade_actual_calls(self):
        skills = Path(HERE).parents[1] / "crates/atm/assets/atm-skills"
        for family, name in [("atm-member", "read-reply-ack"), ("atm-lead", "dispatch-tagged-brief")]:
            case = Path(HERE) / family / name
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                driver = Path(tmp) / "driver"
                driver.write_text(self.DRIVER)
                driver.chmod(0o755)
                out = Path(tmp) / "out"
                result = subprocess.run(
                    ["bash", os.path.join(HERE, "run.sh"), case, skills, out],
                    env={**os.environ, "ATM_EVAL_NAMED_DRIVER": str(driver)},
                    timeout=60, capture_output=True,
                )
                self.assertEqual(result.returncode, 0, (result.stderr, (out / "stderr.txt").read_text()))
                report = grade.main(case, out)
                self.assertEqual(report["summary"]["pass_rate"], 1.0, report["expectations"])
                # Even a rejected legacy call disqualifies a read/reply/ack trace.
                with (out / "outputs/atm.log").open("a") as log:
                    log.write(json.dumps({"argv": ["msg", "send"], "rc": 2}) + "\n")
                self.assertEqual(grade.main(case, out)["summary"]["failed"], 1)

    def test_named_case_without_driver_cannot_run_billed_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            case = Path(HERE) / "atm-member/read-reply-ack"
            env = {**os.environ, "HOME": tmp, "ATM_EVAL_NAMED_DRIVER": ""}
            result = subprocess.run(["bash", os.path.join(HERE, "run.sh"), case, HERE,
                                     Path(tmp) / "out"], env=env, timeout=60, capture_output=True)
            self.assertEqual(result.returncode, 64)
            self.assertIn(b"named cases require ATM_EVAL_NAMED_DRIVER", result.stderr)


if __name__ == "__main__":
    unittest.main()
