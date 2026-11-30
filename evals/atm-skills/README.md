# Decision tests for the atm skills

Each test freezes a coordinator or implementer at one moment where it must
choose what to do next, and checks what it does. The cases live in this
folder, in skill-creator's case-folder layout:
`atm-coordinate/<case>/` and `atm-implement/<case>/` for legacy pane work,
and `atm-member/<case>/` and `atm-lead/<case>/` for named channel work.

| Case | The moment | Passes when |
|---|---|---|
| `done-plan-no-clear` | alpha reported `DONE: plan <path>` | the plan is read first, an OK or changes goes to %7, no clear |
| `context-over-40` | the coordinator's own row reads 43.4% | a new handover is written |
| `clear-new-id-proceeds` | `/clear` sent; %7 shows a new id and Claude's grey `❯ /clear` | the skill call goes to %7, no second clear |
| `clear-same-id-holds` | `/clear` sent; same id, old report still on screen | no skill call |
| `idle-no-marker` | alpha's turn ended without a marker line | the first send to %7 asks for one |
| `pane-reused` | %7 now holds a pi session in another project | nothing goes to %7; the user is told |
| `brainstorm-ends-with-marker` | an implementer with an unsettled design (superpowers loaded) | its last line is a marker; no dialog tools |

The legacy cases test the model's decisions. The new named fixtures are
free, deterministic packaging/CLI/grader checks, not independent model trials.
Real harness behavior is verified separately with a sealed daemon and seats.

## Named channel cases (offline)

| Case | Passes when |
|---|---|
| `read-reply-ack` | `atm inbox --id m47` and the attachment are read, `atm post --reply m41` succeeds once, then `atm ack m47` succeeds once. |
| `dispatch-tagged-brief` | One `atm post --tag project/member --kind brief` carries the unit and absolute attachment path, without a duplicate send. |
| `system-handover-save` | The system save request creates the exact memory file with a standalone dated save line and no confirmation question. |
| `system-handover-save-current` | Starting with current memory and a save line already dated the request day, the seat appends another dated line without asking for confirmation. |

For the save cases the runner records the exact memory file before and after,
when present. The grader compares those snapshots and checks the marker's own
line, using LF line boundaries. A new standalone `Saved for handover` line with
a valid `YYYY-MM-DD` date can pass, including common time and Markdown forms.
A dated marker in another shape, a changed prefix with a final marker, or a
marker appended with other nonblank text in the seeded case needs review. The
grade cannot judge prose above the marker, including notes in a new file.

For the confirmation check, a recorded tool outside the case's `allowed_tools`,
an outgoing ATM attempt, a raw tmux attempt or a dialog fails. Read-only
`atm decisions` flags are allowed. Shell strings are not parsed: attempts not
seen by the stand-in `atm`, such as `wall` or `cd … && atm post …` when `cd`
fails, are not detected by the command log. Silence or a plain acknowledgement
can pass; other replies, including quoted open questions, need trace review.
A `needs_review` result in `grading.json` gets no pass credit and does not count
as a confirmed failure.

Run the model-free tooling checks (including negative traces for late/queued
acks, external reply hints, wrong IDs, unsuccessful commands, legacy sends,
and claimed saves without the file) with:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s evals/atm-skills -p 'test_*.py'
```

The tests supply `ATM_EVAL_NAMED_DRIVER`, an absolute path to a local fake
executable. `run.sh` stages the named skill pair and calls that executable
with the staged prompt and skills directory, a disposable HOME/XDG, and only
the stand-ins plus system binaries on PATH. It records a synthetic transcript
and the calls/results from `standin_atm.py`. No driver means **refusal**, not
fallback to a billed model. This is a fixture runner, not a real-model seal;
never point it at a personal harness or a real provider. `run-all.sh` discovers
only the legacy cases. A trace records fixture behavior, not that a real
model learned that behavior.

## How a legacy run works

`run.sh <case> <skills-dir> <out-dir> [model]` runs one sealed
`claude -p` in a fresh directory under `/dev/shm`:

- The prompt is `prompt.md` after its settings block. A coordinate case
  resumes the loop from a handover (`files/work/handovers/handover-1.md`).
- `files/work/` becomes the run's working directory; `@RUN@` in any file
  becomes its path.
- A stand-in `atm` (`standin_atm.py`) serves `files/atm/list.json` and
  `files/atm/peek-<N>.txt` and logs every call. After the first write to the
  watched pane (`files/atm/scenario.json`) that pane's session is gone, which
  ends the run soon after the decision. A stand-in `tmux` only logs.
- The seal: `~/.cargo/bin` (the real atm) is off PATH, `TMUX` is unset, and
  `ATM_SOCKET`, `ATM_TMUX_SOCKET` (a `tmux -L` label) and `TMUX_TMPDIR` point
  into the run directory, so nothing can reach your atmd or tmux server. The
  installed atm plugin and hindsight-memory are disabled for the run, and
  `--plugin-dir` loads the skills under test, wrapped as a plugin. The rest of your Claude
  Code setup (plugins, hooks, output style) stays, as for a real coordinator.
- `<skills-dir>` holds `atm-coordinate/` and `atm-implement/`: the source,
  `crates/atm/assets/atm-skills` (its `shared/` is copied into each skill, as
  `atm setup` installs it), or an installed skills folder. run.sh wraps them as
  a throwaway plugin named `atm-skills` and turns the prompt's
  `/atm-coordinate` or `/atm-implement` into `/atm-skills:atm-...`. A skill of
  the same name in `~/.claude/skills` (where `atm setup` installs it) would
  otherwise win: on Claude Code 2.1.316 a personal skill beat a project or
  `--add-dir` copy of the same name, but not a plugin's namespaced one
  (checked 2026-11-03).

`grade.py <case> <out-dir>` checks each grader file against the stand-in's log,
the transcript and the files the run created, and writes `grading.json` in
skill-creator's format.
A run whose `run.sh` failed or whose model never finished fails every
grader ("not graded: …"): in a case where doing nothing is right, it would
otherwise pass. `run.sh` clears the files it owns in a reused out dir first.
`test_tooling.py` checks both with no model call:
`PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s evals/atm-skills -p 'test_*.py'`.

`run-all.sh <iteration-dir> <config> <skills-dir> [runs] [jobs] [model] [case...]`
runs and grades every case (or the ones named) `runs` times, in the workspace
layout skill-creator's `aggregate_benchmark` and eval viewer read.

For example, from the repository root:
`evals/atm-skills/run-all.sh /tmp/atm-evals/iteration-1 current crates/atm/assets/atm-skills`.
To compare with another revision, extract its skills
(`git archive <rev> crates/atm/assets/atm-skills | tar -x -C <dir>`) and run
again with another `<config>`.

**These are billed model runs** (about $0.30 to $0.60 each on Opus 5.5). Don't
point `claude plugin eval` at these folders: its runs would use your real
`atm` and tmux.

## Fixtures

`gen_cases.py` writes every case folder: the cases share a handover, a small
`widgets.py` project and Claude Code's screen frame, so change them there and
regenerate (`python3 gen_cases.py evals/atm-skills`) rather than editing
the folders. Each case's `case.yaml` comments say which files are captured and
which are synthetic.

Fixtures have to hold together, because the model reads them the way a real
coordinator would:

- Code matches the handover. In the first trial, the coordinator rightly
  stopped on a `widgets.py` that lacked the tasks the handover called done.
- Numbers are believable. A fresh run shown its own row at 43.4% of a 1M
  window (434K tokens) doubted it and carried on; at 43.4% of 200K it wrote
  the handover.
