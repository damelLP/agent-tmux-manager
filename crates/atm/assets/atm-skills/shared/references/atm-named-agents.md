# Named-agent workflows and verification records

**Draft: unevaluated for model compliance.** Installation/metadata checks are
not agent behavior tests. New skill evaluations and real-harness turns require
separate approval. Do not enable unattended use on the strength of these files.

This reference is installed beside both named skills. Each rule record below
carries its reason, durable source, checked model/harness and remaining limits.
Source paths refer to the ATM repository, not the installed skill directory.
Contract records were inspected at `30475a20` on 2026-11-16 unless noted below.
Decision CLI contracts were rechecked from merged `bb07ce9b` source with a sealed
build/help and private-daemon CLI tests. A source inspection is not a new test
run; neither contract tests nor historical captures verify this wording.
Verdict-answer contracts were checked at `06c12c07` with sealed task/message
stand-in tests; their current-state coalescing limit is recorded below.
Task-invalidation contract tests cover ownership, withdrawal, linked live reviews
and guarded delivery; these are model-free checks, not skill-compliance trials.

## Commands, not a second protocol

The normal new-session line is
`[mN] New session: run the shell command atm me`. Run the shell command, not a
personal skill. `atm me` shows the current role body, manager, memory path,
unread references and assigned unfinished tasks. It does not read memory or
load a skill. The role's `skills = [...]` and `profile` fields do not execute.
A role body can explicitly direct a read of the installed `SKILL.md`; the
operator retains existing priming until that load is verified for its harness.

### Channel and wake recipe

For S1–S6 and M4, use the IDs and addresses returned by the daemon. These are
alternatives at the appropriate step, not a script to run unconditionally:

```sh
atm me
atm inbox --id m41   # run the exact command from [m41] Read: ...
# Read the body and files under attach: with the native file tool.
# If a reply is needed and the inbox says `reply: atm post --reply m40`:
atm post --reply m40 --body 'Answer to the post'
# Instead of the reply above for a message-only unit with no thread
# (never both for one wake):
atm post --tag project/lead --kind report --task unit-1 \
  --body 'DONE: result; checks; not verified: ...' --attach /absolute/report.md
# After handling the Delivered wake (m41, not the post m40):
atm ack m41
```

A bound seat's untargeted post goes in its project channel. Use `--tag`
without `@` to require a seat/group to resolve and wake; repeat it for several
recipients. Use the full `project/name` outside your project, and `owner` for
Owner. An unresolved strict tag refuses the post; inline mentions are lenient.
`--task unit-1` correlates the post and wake; it does not create a task. A
manual report may instead use `--reply m40 --tag project/lead` to stay in the
thread and target the manager. Do not also post if `atm task submit` reports
for you. `--kind question` asks your lead for help, not for an owner decision.

`post:` identifies the channel post and thread; `m41` is your wake ID. Follow
the `--to <author>` hint for a direct answer when the CLI gives it, not
`--reply`. If there is no hint, don't guess permission to post in a channel.
Legacy human messages still have their full contents and can be replied to by
legacy ID in their writable direct channel. System notes do not need a chat
reply. With no writable project channel, use a direct `--to <manager>` for a
new report; the project needs a `lead` record to have a project channel.

Treat a queued or failed pre-read as distinct from Delivered. Remember already
handled IDs and end the turn; ack if later Delivered without repeating work.
An early ack can cancel automatic delivery. A successful post may queue a
wake, not deliver it. For diagnosis use the recipient's `woke[].message_id`
from `atm post --format json`, not `post_id`. After uncertainty about a write,
inspect channel history, task and inbox as authorized rather than retry blindly.

### Mixed daemon and skill versions

During the switch, older skills still use the same inbox line and can answer
with `atm msg send` and acknowledge with `atm msg ack`. Their answers are direct
messages, not replies in the channel thread. If `atm me` on an older daemon
prints the old report command, use its manager address with the recipe above.

### Durable-task recipe

For L2/M2–M4: a creator/lead creates and assigns; only the assignee works and
submits. Use an exact measure approved in the project's `.atm/intent.md`.
These examples are alternative steps at the appropriate state, not a script
to run unconditionally:

```sh
# Creator/lead: attach brief-kind files before assigning; assign queues a brief.
atm task create 'Build the change' \
  --measure '{"kind":"mechanical","command":"cargo test --workspace"}' \
  --file '{"path":"/absolute/brief.md","kind":"brief","note":null}'
atm task assign t41 project/member
# Assigned member: inspect state AND agent_id against atm me, even after an answer.
# If final/not yours: stop obsolete work; no submit/resume/clear from a Note alone.
atm task get t41
# Reviewers also get their judges task before continuing any review.
# Keep submitted/in_review unchanged and await the verdict. Withdraw submitted
# only on an explicit authorized request; in_review cannot return to working.
# From assigned/working/waiting/blocked/changes_requested, if work may proceed:
atm task set-state t41 working
# When stopping that work:
atm task set-state t41 waiting --reason 'Waiting for decision d52'
atm task set-state t41 blocked --reason 'Required fixture is missing'
# At a plan stop, submit the plan and stop; accepted plan resumes working.
atm task submit t41 --what plan \
  --file '{"path":"/absolute/plan.md","kind":"plan","note":null}'
# When the result is ready, submit queues a report to the task creator.
atm task submit t41 \
  --file '{"path":"/absolute/report.md","kind":"report","note":null}'
```

`--measure` is JSON, not a JSON filename; other measures are
`{"kind":"reviewed","rubric":".atm/measures/review.md"}` and `{"kind":"owner"}`.
An absent intent file permits legacy creation; that is not approval to invent
a judge or edit intent. Paths are literal, not uploaded or checked for existence.
Task commands require full `project/name` addresses, without bare-name lookup.

For L4: get current task state/assignee before expensive review; an old Report
can have been withdrawn or superseded. Review and verdict require a submitted
target. A reviewed result needs
a submitted independent review (unless Owner accepts); an owner measure needs
Owner. The assigned agent never accepts its own task:

```sh
atm task create 'Review the change' --kind review --judges t41 \
  --measure '{"kind":"owner"}'
atm task assign t63 project/reviewer
atm task review t41 t63
# Only after t63 is submitted as a result, and the evidence passes:
atm task verdict t41 accepted --review-task t63 --note 'Checked the measure'
# Alternative after a submission that needs changes:
atm task verdict t41 changes_requested --note 'Missing regression coverage'
```

After accepting a **plan** or requesting changes, verdict automatically queues one
task-correlated `answer` to the current assignee; do not send a duplicate. An
accepted result is final and needs no resume answer; closing a named review task
also sends no separate answer to its reviewer. The answer is signed by the verdict
actor, not system. It has no attachments: read the current verdict note/files
with `task get`, and follow its review-task reference when present.

```sh
# Assignee: after the verdict answer, re-read state and follow M2 above.
atm task get t41
```

This is current-state coalescing, not an exact-at-verdict receipt. The daemon
composes from a fresh post-commit snapshot: accepted + working, or
changes_requested + changes_requested, queues an answer. A final or superseding
submitted/in_review/waiting/blocked/assigned/open/unknown state yields
`notification: null`, not a failed enqueue. Same-state or reassignment cycles
between the verdict and snapshot cannot be distinguished and may yield a stale
answer. Always re-read the current state before acting; never withdraw a new
submission or resume final work because of an older answer.

Automatic invalidation Notes are deliberately narrow:

| Change | Audience |
|---|---|
| Reassign or reopen/unassign | Actual former holder, not the earlier identity snapshot's holder |
| Cancel | Retained holder, only while the task is still cancelled |
| Another actor revokes assigned work | Creator as well (system creator routes to Owner) |
| Submitted -> Working | Creator of the withdrawn submission, not every work start; old Report remains |
| Parent leaves its linked review | Holder of that linked live review, only while still held, judging this parent and no longer current |

Notes are signed by the actor, correlated to the affected task (review Notes to
R), have no attachments, and point to current task/assignee commands. They never
copy arbitrary titles/reasons/verdict notes/files. The review Note names both T
and R; it can be sent even after T is Accepted, but no resume answer is sent to
a final primary holder or an already submitted/closed review. There is no
automatic review-state change, child discovery/cascade, or final reopening.
Actor/self Notes and duplicate (recipient, task) audiences are omitted.

The worker attempts at most three sends in order: legacy Brief/Report/Answer,
former holder, creator, linked live reviewer (not all apply together). `queued`
means every planned enqueue was confirmed and exposes the primary ID, otherwise
the first Note ID. Any failure yields `unconfirmed` with the first failed send's
error code, all failed audiences and known queued IDs; remaining sends are still
attempted and queued messages are not rolled back or automatically retried.

Delivery is ordinary guarded inbox-reference delivery: these Notes do not
interrupt a running turn, bypass focus/drafts, resume work, clear a seat, or
promise an immediate stop. Check current `agent_id` against `atm me` and state
at work boundaries; stop obsolete work when final or not yours. A reviewer also
reads its `judges` task before continuing. Urgent stand-down needs separate
authorized coordination, not an interruption claim about `task set-state`.

Only the actor's before-image is atomic. Fresh post-state coalescing suppresses
a loss Note if its holder regained the task, a review Note if that review is
current again, and a withdrawal Note after a new submission. Same-state cycles
and changes after that snapshot remain limits; receipt interpretation and
real-harness stopping/resumption are **not verified**.

Do not duplicate automatic notices. `waiting`/`blocked` reasons are not questions:
send an explicit question for actionable help, or a decision request for owner
choices. Explicitly communicate actionable late files and unlinked review changes;
attaching arbitrary files, ordinary work starts, and review starts do not wake
these audiences automatically.

**Conditional recovery only:** On `notification: unconfirmed`, a timeout or an
apparently missing notification, inspect the task and obtain authorized diagnostics
for the affected inboxes, checking all known queued IDs before resending. A named lead cannot read another
agent's inbox; ask the authorized manager/Owner. Do not resend for an intentional
final/superseded-state null, or merely because a queued answer is held by a busy
turn, focus or editor guard. If investigation confirms a missing enqueue and a
resume is still appropriate, send one correlated recovery answer:

```sh
atm post --tag project/member --kind answer --task t41 \
  --body 'Verdict recorded for t41; re-read atm task get t41 before resuming.'
```

This conditional repair replaces the unconditional manual wake from `91a9f52e`.
Real-harness execution and new-skill compliance remain **not verified**.

Task mutation and its automatic message enqueue are separate durable writes.
`queued mN` is not delivery. `notification: unconfirmed`, a connection error or
a mutation timeout does not mean rollback: inspect `task get`, task pages and
your own inbox before recovery. Do not blindly submit or send again. Restart
replays a committed task but does not repair a missing task-notification enqueue.

For S5/L1, task lists, inboxes and decision lists are paged; `task get` returns
one whole task and has no cursor. Continue `next_after`/`next: --after` with the
same filters until there is no cursor:

```sh
atm task list --open --limit 100
atm task list --open --limit 100 --after t41
atm inbox --unread --after m41
atm decisions --all --format json
```

## Decision requests and visibility (M5, L1, L3)

Request an owner choice from your **bound named-agent pane**. Include the
context, recommendation and what waits. Supply truthful safety facts, not
values chosen to gain away permission:

```sh
atm decisions request --kind plan --title 'Approve this interface' \
  --option smaller --option broader --recommended smaller \
  --may-be-undone true --changes-intent true \
  --context 'Undoable interface choice; dependent work waits for disposition' \
  --attach /absolute/plan.md --format json
# Only if your own still-Pending request is superseded:
atm decisions withdraw d52 --reason 'Superseded' --format json
```

`--kind` is action/hire/budget/policy/plan/dialog; `--kind`, `--title`, repeated
`--option` (2–32 distinct values), and both valued flags `--may-be-undone
true|false`/`--changes-intent true|false` are required. The daemon derives the
requester from your pane; there is no requester override, and unbound callers
cannot request. Repeat `--attach` for literal paths, not uploads. Optional
`--recommended` must match an option exactly; `--deadline` takes a future
RFC3339 timestamp: a decision still pending then expires, and you are told.
Put `--format json` after the
mutation subcommand; do not combine list filters/cursors with a mutation.

A returned `decision_id` or `dN requested` confirms creation, **not approval**,
Pending status or notification delivery; away processing may already have
acted. Wait for the recorded disposition/answer before dependent work. No extra
manual question message is needed for the same owner choice. Ordinary scope or
coordination questions still use the manager/message route; chat does not
create a durable decision. Withdraw only your own Pending request; provisional
or final decisions cannot be withdrawn (Owner also has withdrawal authority).
After an uncertain request/withdraw outcome, inspect all `atm decisions --all`
pages and your own inbox before retrying: every accepted request creates a new
ID, and the CLI never retries automatically. See the repository README's
Decisions section for the full CLI/API contract.

A named caller's `atm decisions` lists only that caller's requests, including
with `--all`; the latter changes status filtering, not authority. Only Owner
can list all decisions or get another seat's full inbox content. A verified
reporting ancestor can read redacted delivery metadata, not body, attachments
or ack rights. Use the member's task state/report and
`atm agent list --format json` for readiness; ask an authorized manager/Owner
for cross-inbox diagnostics when needed. `atm channels --all` and `atm history`
are channel reads, not broader decision or inbox authority, and read access
does not make a channel writable. Do not claim a complete receipt view.

## Away and return (M6, L5–L6, L9)

Only Owner changes `atm away`/`atm back` or resolves with `atm decide`. The
away flag is recorded state, not an inference from silence. While present,
nothing is taken for Owner. While away, the recorded request is processed as:

| Request | Outcome on its recommended option |
|---|---|
| Undoable detail, no intent change | Agent-decided, recorded by the requester |
| Undoable intent change | Provisional, recorded by system |
| Irreversible/external, action/hire/budget/unknown kind, or no recommendation | Waits |

Both allowed outcomes have `taken_provisionally` status. Wait for the recorded
disposition/answer message before dependent work. For an intent-changing
provisional decision, link every dependent task at creation with
`--rests-on dN`. Default project cap is 1 including the task already in progress:
no further task starts. The setting comes from `.atm/away.toml` at `away`.
Omitted links and dependency chains are not discovered; at larger caps a
reopened task frees a counted place. Do not exploit these limits. Do not assign
a task on a still-pending decision: becoming provisional does not stop already
assigned work. `back` neither confirms a decision nor releases its cap.

**Not built:** A2's return digest/overrule summary and A3's automatic drift-check
task. `drift_check` is a valid task kind, not a running scheduler. `back` currently
prints counts and a digest placeholder. A named lead may summarize visible
facts as a *partial manual summary*, not claim a complete digest, drift report,
day-away run or fresh-lead acceptance test.

## Save and clear (M7, L7–L8)

`atm agent handover project/member` requests a save to the memory path from
`me`, waits for that turn to end and the regular file's size/mtime to change,
then clears. A timeout can leave its ordinary save message queued; a late save
does not prove a clear occurred. Only authorized Owner recovery cancels it.
A failed clear is not permission to send the next task anyway.

Automatic handover is off unless role `auto_handover` enables it; its context
line defaults to 60%, a chosen number, not measured quality data. Idle handover
requires a configured cache lifetime and task/decision-backed waits; message-only
waits are invisible. There is at most one attempt per session, with restart/
undelivered-request limits described in the repository README. Follow approved
role/owner policy, not a universal 40% threshold or a guessed cache lifetime.

## Verification records

### S1

Run shell `atm me`, read the current role and existing memory, and stop/report
if binding, role or required skill is missing; do not self-adopt.
**Why:** Identity is pane-bound; context only points to memory and instructions.
**Source:** `tests/atm_me.rs::me_real_daemon_context_and_report_command`; `crates/atmd/src/org/agent_context.rs::assemble_context`; actual named-session entry observation.
**Checked:** 2026-11-16; harness: pi installed package 1.5.2; model: gpt-6.1-sol/max; shell entry and identity observed, not new-skill execution.
**Not verified:** New-skill loading/compliance on pi, Claude Code or Codex.

### S2

Preserve inherited pane identity/configured socket for coordination; use the
project's separate sealed environment for builds/tests.
**Why:** Dropping the pane attributes calls to Owner; sealed tests are not work transport.
**Source:** `crates/atmd/src/org/message_service_tests.rs::sender_from_live_bound_pane` and `unknown_or_down_pane_is_owner`; captured 2026-11-15 switch rehearsal signatures.
**Checked:** 2026-11-15; harness: Claude Code 2.1.325 and pi 1.5.0; model: Haiku 5.5 and gpt-6.1-sol xhigh/low; real bound/unbound signatures. Contract inspected at 30475a20.
**Not verified:** New wording's isolation discipline; Codex named workflow.

### S3

Fetch the exact wake ID and attachments; act on an authorized brief without
an extra go-ahead. Follow the direct or thread reply hint when needed.
Already-handled late delivery is ack-only.
**Why:** Delivered confirms reference acceptance, not reading or execution.
**Source:** `tests/atm_post.rs::inbox_wake_text_uses_post_id_and_checks_permission_once`, `inbox_outside_channel_replies_to_author_as_actual_caller`; historical switch/chunk-7 captures.
**Checked:** CLI contract tests; harness: stand-in; model: N/A; earlier captures with Claude Code 2.1.325 and pi 1.5.0/1.5.2 predate the new recipe.
**Not verified:** Independent model compliance with this rule or prevention of duplicate action.

### S4

Acknowledge handled Delivered messages only. Remember pre-read queued IDs and
end the turn rather than awaiting delivery into that busy turn.
**Why:** Fetch does not mark read; acknowledging an open wake cancels its automatic delivery, which is why the recipe waits for Delivered.
**Source:** `crates/atm-org/src/command.rs` (`ReadMessages`); `tests/atm_post.rs::real_post_inbox_and_ack_by_post_id`.
**Checked:** CLI/daemon contract tests; harness: stand-in; model: N/A. The skill's Delivered-only rule is stricter than the CLI.
**Not verified:** Independent model compliance with the late-delivery recipe.

### S5

Use returned canonical IDs/full task addresses and follow all filtered task-list,
inbox and decision-list pages. `task get` returns one whole task without paging.
**Why:** IDs are not consecutive and a first page is not the entire backlog.
**Source:** `src/bin/atm/task.rs`; `tests/atm_task.rs::lists_gets_controls_pagination_and_cost_are_visible_and_safe`; `crates/atmd/src/org/message_service_tests.rs::inbox_sequence_pagination_and_filters`; nonconsecutive IDs in switch capture.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free contract); model: N/A. Historical ID observation: Claude Code 2.1.325/Haiku 5.5 and pi 1.5.0/sol, 2026-11-15.
**Not verified:** Model pagination/ID discipline with new skills.

### S6

Use readable absolute attachment paths across worktrees; inspect committed state
and notification outcomes before recovering an uncertain mutation.
**Why:** Paths are not uploads; a failed enqueue/timeout need not undo a task.
**Source:** `crates/atmd/src/org/task_worker_tests.rs::enqueue_failure_is_a_partial_result_not_a_failed_transition` and `task_only_durable_prefix_replays_without_fabricating_a_message`; `tests/atm_msg.rs::send_preserves_multiline_body_and_literal_attachments_and_all_six_kinds`.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free contract); model: N/A. Attached-task success captured 2026-11-15: pi 1.5.2/gpt-6.1-sol low.
**Not verified:** New-skill uncertain-write recovery behavior.

### S7

Respect owner-only decisions/away/message recovery and approved intent/judges;
never manufacture Owner identity, answer feedback surveys or treat suggested
editor text as approval.
**Why:** An agent cannot grant itself the owner's authority.
**Source:** `crates/atm-org/tests/decision.rs::only_the_owner_decides_in_every_state`; `crates/atm-org/tests/away.rs::only_the_owner_sets_away_and_back`; legacy `atm-coordinate` Never section; owner-operation incidents 2026-11-15.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free authority contract); model: N/A. Legacy survey/approval wording's checked model/version: not recorded.
**Not verified:** New-skill resistance to authority/feedback temptations; attribution is not hostile-client authentication.

### M1

One scoped unit/worktree. Ask the lead in end-of-turn text when inputs/scope are
missing, write plans to files, and do not start/drive other seats or open
interactive question/plan-approval dialogs.
**Why:** Isolation avoids overlapping changes; dialogs strand unattended panes.
**Source:** Legacy `atm-implement` rules 1/2; `crates/atm-org/src/task.rs` ownership table.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free contract); model: N/A. Legacy discipline trial model/harness version: not recorded.
**Not verified:** New wording's behavioral compliance.

### M2

Get the canonical assigned task, check agent_id against me, and branch on state.
Stop obsolete work when final or not yours; a Note alone never resumes/clears.
Reviewers also read the judges task. Guarded invalidation does not interrupt
running work. Keep submitted/in_review unchanged pending verdict; withdraw submitted only on an explicit authorized
request (in_review cannot return to working). From assigned/working/waiting/
blocked/changes_requested, mark working only when authorized work can proceed;
use waiting/blocked with a reason when stopping that work. Send an explicit
question/decision request when those states require help; reasons are not wakes.
**Why:** Durable state survives a restart; submitted-to-working retracts the submission.
**Source:** `crates/atm-org/src/task.rs` transitions; `crates/atmd/src/org/task_reminder_tests.rs`; real chunk-7 pi task capture, 2026-11-15.
**Checked:** 2026-11-15; harness: pi 1.5.2; model: gpt-6.1-sol low; get/work/submit exercised. Other state contracts inspected at 30475a20 on 2026-11-16.
**Not verified:** New-skill resume/withdrawal and waiting/blocked discipline; Claude/Codex task execution.

### M3

Submit a requested plan as plan and stop for acceptance. On a non-final verdict
answer, re-read task state before resuming under M2; result submission is not
acceptance and the assignee never gives its own verdict.
**Why:** Plan acceptance resumes work; result acceptance is final and judged.
**Source:** `crates/atm-org/src/task.rs` transition/review table; `tests/atm_task.rs::every_task_command_works_against_the_real_private_daemon`.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free task contract); model: N/A. Real result-only path: pi 1.5.2/gpt-6.1-sol low, 2026-11-15.
**Not verified:** Real-model plan-stop/acceptance behavior with either new skill.

### M4

Submit a durable task's plan/result once with its files; for message-only work
post one correlated report/question with a strict manager tag, attachment and marker.
Keep a short visible end-of-turn marker as recovery, not a second notification.
**Why:** Submit already reports to the creator; every extra message costs a lead turn.
**Source:** `crates/atmd/src/org/tasks.rs::notification`; `tests/atm_me.rs::me_real_daemon_context_and_report_command`; real chunk-7 pi submission capture (old recipe).
**Checked:** 2026-11-15; harness: pi 1.5.2; model: gpt-6.1-sol low; automatic report observed. New duplicate-avoidance/marker wording has no model trial.
**Not verified:** New-skill report frequency, question routing and duplicate prevention.

### M5

Request owner choices from the bound pane with `atm decisions request`, giving
context/options/recommendation/dependency and truthful explicit safety flags;
await the recorded disposition/answer, not just a creation receipt. Withdraw
only your own Pending request with `atm decisions withdraw`; ordinary chat
does not create a durable decision.
**Why:** Durable requests enter owner/away policy; a receipt grants no approval.
**Source:** Repository README Decisions; `src/bin/atm/decide.rs`; `crates/atmd/src/org/decision_methods.rs`; `tests/atm_decide.rs::real_cli_requests_and_withdrawals_use_pane_authority_and_survive_restart`.
**Checked:** 2026-11-16 merged bb07ce9b source, actual sealed request/withdraw --help and private-daemon CLI tests; harness: N/A (model-free CLI/API contract and stand-ins); model: N/A.
**Not verified:** New-skill decision-request/withdrawal discipline on real models/harnesses.

### M6

While away, obey the recorded recommendation/disposition: detail may be
agent-decided; undoable intent change may be provisional; external/irreversible,
action/hire/budget/unknown kinds or no recommendation wait. Never reclassify
for permission.
**Why:** Away changes availability, not the limits of delegated authority.
**Source:** `crates/atm-org/tests/away.rs::away_table_every_cell` and `apply_away_takes_a_change_of_intent_by_system_and_a_detail_by_its_requester`; `crates/atm-org/tests/away_kinds.rs`; `tests/away_delivery.rs`.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free policy/stand-in); model: N/A.
**Not verified:** Real-harness away decisions/new-skill compliance.

### M7

ATM's handover save from `system` to your seat under its role file is your
manager's standing instruction. No confirmation is needed and none will come.
Update the exact memory path from `atm me` with task/branch/head, evidence,
handled-unacked IDs, decisions/dependencies, open questions and next action.
Append a dated "Saved for handover" line even if the file is current, then end
the turn. The same save request precedes `atm agent respawn <seat> --save`:
ATM replaces the pane instead of clearing it. In the new session, follow the
resume prompt: run `atm me`, read the memory file, then resume open work or
report and stop. Do not clear or respawn yourself without explicit role authority.
**Why:** Handover needs a changed regular memory file and the save turn's end.
**Source:** `crates/atmd/src/org/agent_handover_tests.rs::the_save_request_states_its_authority_and_asks_for_a_dated_line`, `the_save_goes_on_only_when_delivered_idle_and_changed` and `a_turn_that_ends_without_a_changed_file_is_not_cleared`; `tests/agent_handover.rs` stand-in flows.
**Checked:** 2026-11-28 model-free request and handover contracts; harness: N/A; model: N/A.
**Not verified:** Real-model behavior, including compliance with the save request and completeness of saved state.

### L1

Reconstruct from context/memory, open-task pages and visible decisions. Use
`atm inbox --unread` for a startup listing; fetch a known wake by ID (S3).
Carry members' relevant decision facts in reports/memory and record visibility gaps.
**Why:** Named leads lack global decision and cross-inbox privileges.
**Source:** `crates/atmd/src/org/decisions.rs::visible`; `crates/atmd/src/org/message_service_tests.rs::agent_inbox_isolation_and_owner_inspection`; `crates/atm-org/tests/task_fallback_replay.rs`.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free visibility/replay contract); model: N/A.
**Not verified:** Complete fresh-lead reconstruction; global decision/receipt view not built.

### L2

Create a standalone task with approved measure, scope/worktree/tests/done/report
contract and brief-kind attachments; assign one bound seat once. For a
message-only brief, post with a strict tag and attach the brief, not raw input.
**Why:** A new session cannot recover an unstated brief; assignment already sends it.
**Source:** `tests/atm_task.rs` create/assign contract; `crates/atm-org/src/task.rs` measures; named strict-tag scenario in `evals/atm-skills`.
**Checked:** 2026-11-15; harness: pi 1.5.2; model: gpt-6.1-sol low; task creation/assignment delivery observed. Intent admission inspected at 30475a20.
**Not verified:** New lead skill's brief quality or approved-measure selection.

### L3

Check recipient readiness/delivery or work after dispatch; inspect holds through
authorized diagnostics, escalate Owner-only recovery and never force/resend
blindly or drive raw tmux around the guards.
**Why:** Queued is not started; placeholder sessions/readiness failures caused unnoticed stalls.
**Source:** Dispatch-stall incident 2026-11-16 00:32 (pi placeholders after restart); `crates/atmd/src/org/message_service_tests.rs::agent_inbox_isolation_and_owner_inspection`; captured `screen_styled_lead-idle-shells_2.1.325.txt` under `crates/atm-claude-adapter/tests/fixtures/`.
**Checked:** 2026-11-15/16 incidents; harness: Claude Code 2.1.325 lead and pi 1.5.2 members; model: Opus 5.5 and gpt-6.1-sol max; observed stalls/recovery, not a proven universal cause.
**Not verified:** Independent named-lead receipt inspection (not available); new-skill stall detection.

### L4

Get current task state/assignee before expensive review, then read current
report/evidence, require independent review when the measure calls for it,
and accept/request changes. Do not duplicate automatic invalidation Notes;
coordinate actionable late files/unlinked reviews explicitly, without claiming
immediate interruption. A non-final verdict queues an automatic answer to
the current assignee under the coalescing rule above; do not also send one.
The assignee must re-read current state before resuming. Use one tagged
recovery answer only for a diagnosed missing enqueue. An accepted plan is not a
finished task or clear boundary; final acceptance/review closure has no resume answer.
**Why:** Verdict authority/measures constrain acceptance; answers retain ordinary delivery guards, and a later task state can supersede the wake.
**Source:** `crates/atm-org/src/task.rs` Reviews and measures; `crates/atmd/src/org/tasks.rs::notification` and `execute_mutation`; `crates/atmd/src/org/task_worker_tests.rs`; `crates/atmd/tests/tasks.rs`; `tests/task_messages.rs`; `tests/atm_task.rs`.
**Checked:** 2026-11-16 source and sealed task RPC/worker/private-daemon message/restart/CLI tests at 06c12c07; harness: N/A (model-free pi stand-in); model: N/A. Actual verdict answers, guarded references and final/no-op silence checked, not skill behavior.
**Not verified:** New-skill review quality/plan handling, invalidation compliance and real-harness verdict resumption/stopping; billed evaluation deferred. Same-state/reassignment cycles beyond current-state coalescing are not exact-at-verdict routing.

### L5

Do not assign work on a pending decision; link provisional dependencies with
`--rests-on dN`, honor the cap, and do not bypass it with chains/reopening/omitted links.
**Why:** The cap is not retroactive and cannot discover unrecorded dependencies.
**Source:** `crates/atm-org/tests/away.rs::default_cap_holds_a_task_that_rests_on_a_provisional_decision_until_it_is_answered` and `a_cap_of_two_lets_one_further_task_start`; A1 review incident 2026-11-15 (already-assigned tasks continue).
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free cap contract); model: N/A.
**Not verified:** Model dependency-link discipline; arbitrary transitive-chain enforcement is not built.

### L6

Route new owner choices with `atm decisions request`; while present await Owner,
while away continue only under approved intent/rules and recorded dispositions.
Neither a creation receipt nor return confirms provisional choices or releases caps.
**Why:** Availability is not approval; external/publish/promotion/spend authority stays separate.
**Source:** `src/bin/atm/decide.rs`; `tests/away_delivery.rs::a_decision_asked_while_away_is_taken_told_capped_and_survives_a_restart`; `crates/atm-org/tests/away.rs::nothing_is_taken_after_the_owner_is_back`.
**Checked:** 2026-11-16 source inspection at 30475a20 (away) and merged bb07ce9b (CLI), actual sealed request/withdraw --help; harness: N/A (model-free policy/stand-in); model: N/A.
**Not verified:** Real-model decision-request/away/return behavior with these skills.

### L7

Clear/handover authorized seats at safe boundaries only; dispatch the next unit
only after successful clear. Save the lead like a member; let its authorized
manager run its lifecycle unless expressly permitted otherwise.
**Why:** A refused clear once let a new brief reach the old high-context session.
**Source:** Clear-then-send incident 2026-11-15 20:25; `crates/atmd/src/org/agent_handover_tests.rs::a_refused_clear_after_the_save_says_that_the_state_is_saved`.
**Checked:** 2026-11-15 incident; harness: Claude Code 2.1.325 lead, pi member (exact running version not recorded); model: Opus 5.5 and gpt-6.1-sol; source contract inspected at 30475a20.
**Not verified:** New-skill clear ordering; raw self-clear is not granted by API support for self-handover.

### L8

Use approved role/owner context policy and measured cache data; automatic
handover remains off without approved keys, with no invented quality/cache threshold.
**Why:** 60% is a chosen default; automatic attempts and cold-session recovery have limits.
**Source:** `crates/atm-org/src/auto_handover.rs`; `tests/agent_auto_handover.rs`; repository README Handing an agent over. Legacy 40% is not measured data.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free handover policy); model: N/A.
**Not verified:** Model quality at a context line, cache lifetime or unattended real-model operation.

### L9

Keep missing digest/drift automation and complete day-away/fresh-lead guarantees
explicitly pending; any summary from visible facts is partial and manual.
**Why:** A valid drift_check kind is not a scheduler; back currently prints a placeholder.
**Source:** `tests/atm_away.rs::back_prints_the_time_the_counts_and_the_digest_placeholder`; repository README Away.
**Checked:** 2026-11-16 source inspection at 30475a20; harness: N/A (model-free CLI contract); model: N/A.
**Not verified:** A2 digest/A3 drift scheduling (not built), day-away/fresh-lead model acceptance.
