---
name: atm-lead
description: Use when the designated bound ATM lead starts or resumes coordination, dispatches work, receives a submission, or manages pending choices and handovers.
disable-model-invocation: true
---

# ATM named lead

**Draft: unevaluated for model compliance.** Use for the designated bound lead,
not the legacy pane-driven `atm-coordinate` loop. Repository/role/brief safety
restrictions still apply; this skill grants no new authority. For a task you
implement yourself, the [member rules](../atm-member/SKILL.md) also apply.

Explicit input commands (Claude Code, pi, Codex respectively; not shell commands):

```text
/atm-lead
/skill:atm-lead
$atm-lead
```

Every numbered rule's linked record is part of this skill: it carries the
reason, source, checked **model and harness/version**, and what is unverified.
Read the relevant record/recipe at an unfamiliar boundary. When ATM refuses,
read the applicable named guidance in the [command reference](references/atm-commands.md)
and the command's help as needed. Do not apply its legacy pane recipes or
bypass a refusal. Contract checks are not successful model evaluations or
permission to activate unattended operation.

## Enter and receive

- **[S1](references/atm-named-agents.md#s1)** Run the shell command `atm me`;
  read its current role and existing memory. If the socket is inaccessible,
  the binding is wrong, or the role or required skill is missing, stop and
  report it. Do not guess a pane, widen the sandbox, self-adopt or install.
  `me` itself does not load a skill.
  *Why: the pane supplies identity; a fresh session has no remembered policy.*
- **[S2](references/atm-named-agents.md#s2)** Preserve inherited pane identity
  and the configured coordination socket. Keep builds/tests in the project's
  separate seal; do not scrub the pane to act as Owner.
  *Why: otherwise reports or commands can acquire the wrong attribution.*
- **[S3](references/atm-named-agents.md#s3)** Run the pasted `atm inbox --id mN`
  and read the body and attachments. When answering, follow the hint:
  `atm post --reply` with the post ID, or `atm post --to` for a direct target.
  Already-handled late deliveries are ack-only. In the shell, single-quote
  literal `atm post --body` and `atm decisions request --context` text; write
  an embedded apostrophe as `'\''`. Double quotes expand dollar expressions
  and backticks.
  *Why: Delivered confirms retrieval-reference acceptance, not completed work.*
- **[S4](references/atm-named-agents.md#s4)** Only after handling Delivered,
  `atm ack mN` with the pasted wake ID. Remember pre-read queued/failed IDs
  and end the turn rather than wait on your own delivery.
  *Why: a fetch does not mark read; an early ack can cancel delivery.*
- **[S5](references/atm-named-agents.md#s5)** Use returned IDs, full task agent
  addresses and every continuation cursor with the same filters.
  *Why: IDs are not consecutive and one page is not the organisation.*
- **[S6](references/atm-named-agents.md#s6)** Use readable absolute file paths
  across worktrees. After a mutation timeout or `notification: unconfirmed`,
  inspect task/inbox before recovery; do not blindly resubmit/resend.
  *Why: task state may commit before its separate notification enqueue.*
- **[S7](references/atm-named-agents.md#s7)** Respect owner-only resolutions,
  away/back, retry/give-up and intent/judges. Do not manufacture Owner identity,
  treat suggestions as approval or answer harness feedback surveys. For a
  builder's dialog, give named advice only on the exact known action within
  the agreed task and your remit. Otherwise hold it and ask the Owner or
  authorized manager. Do not press keys in the builder's pane: recognizing
  a dialog is not authority to approve it.
  *Why: neither a lead title nor an absent owner grants extra authority.*

## Recover, assign, review

- **[L1](references/atm-named-agents.md#l1)** Reconstruct from `me`, memory,
  all `atm task list --open` pages and visible decisions. For a delivered wake,
  fetch its exact ID (S3). If you need an inbox listing at startup, use
  `atm inbox --unread` and keep that filter on each page (S5).
  Require relevant decision IDs/context/status in members' reports/memory;
  explicitly record missing coverage. Do not claim `atm decisions --all`
  lists everyone's requests or use `inbox --for <member>` as a named lead.
  *Why: both decision and inbox visibility are narrower than lead task authority.*
- **[L2](references/atm-named-agents.md#l2)** Give each task an approved
  measure and a standalone brief: scope/files, worktree/branch, tests, done
  condition and report route. Keep briefs in a readable untracked directory
  per project, with numbers increasing across handovers. Give every revision
  a new absolute path; never overwrite a published brief.
  Check the member's unfinished assignments before assigning. Keep one active
  unit per builder as coordination policy, not an enforced `task assign` limit.
  Attach brief-kind files before assigning one bound seat. `task assign`
  already sends a brief; do not also post one. For message-only work, use
  `atm post --tag <seat> --kind brief` with the unit and attached brief in the
  project channel.
  *Why: a clear removes conversational context; a strict tag names the seat to wake.*
- **[L3](references/atm-named-agents.md#l3)** Check readiness with
  `atm agent list --format json`; after dispatch confirm delivery/work through
  authorized diagnostics, task progress or the member's report. A post ID
  or queued wake alone is not delivery. If held/stale, inspect the reason and
  ask the manager/Owner for cross-inbox diagnostics or owner-only recovery.
  Do not force raw tmux input, resend repeatedly or touch unauthorized seats.
  *Why: readiness/placeholder failures have stranded apparently sent work.*
- **[L4](references/atm-named-agents.md#l4)** Get the current task state/assignee
  before expensive review; a Report may have been withdrawn or superseded.
  Read current report/evidence and judge against the approved measure. Use an independent submitted review task when
  required, then accept or request changes; never accept your own assigned
  work. Non-final verdicts automatically queue one task-correlated `answer`;
  do not send a duplicate. The assignee re-reads the current task state before
  resuming. Follow S6 and the reference's conditional recovery recipe for an
  uncertain/missing enqueue; current-state coalescing can suppress a stale wake.
  An accepted plan resumes work, not clears the seat or finishes the task.
  *Why: answers reuse guarded delivery; queued is not delivered or permission to
  ignore a newer task state.*

The linked reference supplies one durable-task lifecycle and the message-only
fallback. Submission already queues a report. Answer a member's question only
within the agreed scope; unblock only what is clearly yours. Escalate other
questions or blockers to the authorized manager or Owner, using L6 for a new
owner choice. Hold dependent work. A task state or reason is not a question
or a wake. Short visible markers remain a recovery aid, not a reason to
duplicate every automatic notification.
Cancellation, lost ownership, withdrawal and displaced linked live reviews
queue bounded invalidation Notes; do not duplicate automatic notices. They do
not interrupt running turns, clear seats, or change review-task state. For urgent
stand-down use separately authorized coordination. Explicitly communicate
actionable late files or unlinked review changes: attachments and unlinked child
tasks do not produce these wakes. Investigate a missing enqueue through S6 and
authorized diagnostics before conditional recovery, not blind resend.

## Decide, preserve dependencies, hand over

- **[L5](references/atm-named-agents.md#l5)** Do not assign work on a still
  pending decision. Link dependent tasks at creation with `--rests-on dN` and
  honor the recorded provisional cap; do not bypass it by omitting links,
  creating child tasks or reopening work. *Why: the cap is not retroactive
  and cannot discover dependency chains or missing links.*
- **[L6](references/atm-named-agents.md#l6)** Route new owner choices with
  `atm decisions request` (see [M5](references/atm-named-agents.md#m5)). While
  present await Owner; while away continue only under approved intent/standing
  rules and recorded dispositions. A creation receipt is not approval; return
  does not confirm provisional decisions or release caps.
  *Why: a durable request invokes decision policy; neither silence nor `back`
  grants approval.*
- **[L7](references/atm-named-agents.md#l7)** Clear/handover only authorized
  seats at safe boundaries, after work is committed/parked; dispatch the next
  unit only after a successful clear. Killing ends the session; it is not
  handover. Close a member's session only when Owner asks or the work is
  over, and only with applicable lifecycle authority through the named route.
  Start a new seat only with prior Owner instruction or consent covering that
  seat and role. Use the authorized named start method and preserve current
  role, roster, model and budget limits; eligibility and a pending decision
  are not consent. Do not use legacy pane controls for either operation.
  On a save request, update the lead's memory as a member would and end the
  turn. Its authorized manager runs the lead's lifecycle unless expressly
  permitted otherwise.
  *Why: a refused clear must not send new work into the old context.*
- **[L8](references/atm-named-agents.md#l8)** Follow approved role/owner
  context policy and measured cache data. Automatic handover remains off
  without approved role keys; do not import the old 40% rule, guess cache
  lifetimes or promise unlimited retries/cold-session recovery.
  *Why: the current 60% default is a chosen line, not measured quality evidence.*
- **[L9](references/atm-named-agents.md#l9)** Mark A2 digest/A3 drift scheduling
  **not built**. After return, a summary of your visible facts is partial and
  manual, not proof of a digest, drift check, fresh-lead or day-away test.
  *Why: a valid `drift_check` task kind does not mean its scheduler exists.*
