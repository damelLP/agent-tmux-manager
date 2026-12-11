# How to write a channel

A channel is a foreground program in any language. Add an entry to [`~/.config/atm-core/config.toml`](../../README.md#chat-channels):

```toml
[[channel]]
name = "relay"
command = "/absolute/path/to/relay"
args = ["run"]
```

The old `~/.local/state/atm-core/config.toml` still works for now if the new file is missing. Existing entries in the state directory's `channels.toml` still work. Define each channel in only one file.

`command` must be an absolute executable path; `args` is optional. Run `atm channel start relay` to start it. The program runs outside any agent, as the user who runs `atmd`, with that user's home directory as its working directory.

## Who a channel is

Add a `people` line and the channel is *scoped*: ATM holds it to the listed people it names.

```toml
[[channel]]
name = "relay"
command = "/absolute/path/to/relay"
people = ["ada", "grace"]
```

ATM knows a scoped channel by the process that calls, not by anything the call says: `atmd` starts each
channel below a keeper process of its own, and whatever runs below that keeper is that channel. A scoped
channel can do three things, and `atmd` itself enforces each of them:

- **Send as one of its people**: `atm send --as @ada ...`. The name must be on its `people` line and be a
  person the owner has listed (`atm person add`). Where she can send is her own reach. A plain send without
  `--as`, another name, the owner's name, `--blocker`, `--wait`, `--fyi`, `--edits` and pictures are refused.
  With `--reply-to`, she must be the sender or the recipient of that message.
- **Read its people's conversations**: `atm history` shows a scoped channel only messages that one of its
  people sent or received, whatever addresses it asks for, also while following. When a schedule comes due,
  the firing itself (the message that starts the agent's turn) is never shown, whoever set the schedule and
  whoever it is for. What the schedule's person then receives is a message to them and is shown like any
  other: the agent's answer, the text of a schedule that only says something (with what its check found),
  and a notice that a run failed or the agent was busy, which can quote the schedule's text. Such a
  message's `reply_to` can name the firing, which the channel cannot read. A person the owner removes from
  the list is no longer shown from that moment. Conversations go by name: a person added again under the
  same name, or a new person given a name used before, brings the earlier conversations under that name
  back into the channel's view.
- **Ask who it is**: `atm me` prints `channel relay, speaking as @ada, @grace`: the people on its line whom
  the owner has listed, which are the ones it can speak as at that moment.

Everything else is refused, including `atm list`, `atm person`, `atm start` and `atm stop`. A new command is
closed to scoped channels until it is opened to them on purpose. The owner's own name can never be on a
`people` line. The line is read when the channel starts: after editing it, run `atm channel start relay`.
`atm channel show relay` prints whom a channel acts as.

Without a `people` line a channel **acts as the owner** and can do all the owner can: start and stop agents,
read every conversation, add people. Use that only for a connector you trust as you trust yourself.

### What the scope does and does not protect against

The scope stops mistakes and steered text, not hostile code.

- It does stop a connector with a bug, or one that a remote person's text has talked into something, from
  speaking as anyone else, reading other conversations or managing agents, as long as it does so through `atm`.
- It does not stop what its people may do anyway: a scoped connector can send any text, and a lot of it, as
  its people to the agents they reach, read those conversations and pass them on to anywhere. An agent may act
  on what such a message says. The reach of the people you put on the line is the real limit.
- It is not a sandbox. The connector runs as your login, outside any box. Code that sets out to get around
  ATM can read ATM's files directly, change `config.toml`, or have another service start a process that ATM
  takes for you. Run only connector code you have read or trust. Running a connector inside a box is planned
  separately.
- If the keeper above a connector is killed outright (the machine runs out of memory, or a `kill -9` hits
  it), `atmd` ends what the keeper left and starts the channel again, and refuses those processes meanwhile.
  If it cannot tell whether they are gone, it goes on refusing them and says so in the channel's log. Two
  cases are not covered and leave a process that ATM takes for you: the keeper is killed while `atmd` itself
  is not running, or a process has left the connector's session and its parent was gone before `atmd` got
  hold of that parent (before the keeper was killed, or in the moments after).
- Two more limits of that clean-up depend on how the machine mounts `/proc`, and concern processes of yours
  that the kernel does not let you inspect: `ssh-agent` and `gpg-agent` ask for that, and a setuid program
  has it while it runs. With `hidepid=1`, `atmd` sees such a process but cannot read it, so it cannot tell
  whether the process belongs to the dead keeper. While one runs, anywhere on the machine, `atmd` never
  counts the clean-up as done: the killed channel stays down, and `atm channel start` and `stop` for it
  wait, until `atmd` is restarted. The channel's log names the process. With `hidepid=2` or `4` (systemd's
  `ProtectProc=invisible` or `ptraceable`), `atmd` does not see such a process at all. One that the
  connector started is then not ended, and a process it starts in a session of its own is taken for you, as
  in the second case above. With the default mount (`hidepid=0`) neither applies.

Use the `atm` command line to exchange messages, as described in the contract below.

## Connector contract 1

This section is the contract between ATM and a connector that someone else writes. It covers the commands and
the JSON format named here and nothing else: other commands, other `--json` outputs, the socket protocol and the
files in the state folder can change in any release.

What the version means: every history line carries `"v": 1`. A release may add a new optional field or a new
option without changing `v`. Renaming or removing a field, or changing its type or meaning, changes `v`.
So a connector must ignore fields it does not know, and should stop with a clear error on a `v` it does not know.

The examples use a person `@ada` and an agent `helper`.

### Addresses and ids

- An agent is written by its bare id (`helper`), a person with `@` in front (`@ada`). A name starting with `#`
  is reserved for groups, which are not built.
- A message id is `m` and a number (`m17`). Numbers only rise, in the order messages were stored, so the id is
  also the order.

### Out of ATM: `atm history`

```sh
atm history --follow --json -- @ada helper     # one conversation, both directions
atm history --follow --json                    # every conversation the caller may read
atm history --json --last 20 -- @ada helper    # the latest 20, then exit
atm history --follow --json --after m17        # everything stored after m17, then new messages
```

- With two addresses it prints their conversation with each other, with one the caller's own conversation with
  it, with none everything the caller may read.
- It first prints the latest `--last N` matching messages (default 50, `0` for none), oldest first. With
  `--follow` it then prints each new message as it is stored and never ends by itself.
- `--after ID` replaces `--last`: it prints every matching message stored after that id, however many, so
  nothing is missed and nothing comes twice. To pick up again after a stop, save the id of each line once you
  have handled it and pass the last one as `--after`. An id that ATM does not hold is refused (the state folder
  was replaced, for example); start again without `--after` then.
- If `atm history --follow` exits, start it again.
- Standard output is one JSON object per line, UTF-8, each ending in a newline. A line is at most about 1 MiB.

Fields of a line:

| Field | Type | Present | Meaning |
| --- | --- | --- | --- |
| `v` | number | always | Format version, `1`. |
| `id` | string | always | The message's id, such as `m17`. |
| `from`, `to` | string | always | Sender and recipient addresses. |
| `body` | string | always | The text. Never empty, at most 262144 bytes. May span lines. |
| `reply_to` | string or `null` | always | The id of the earlier message this one answers or follows up. |
| `also_answers` | array of strings | only when not empty | Other message ids that this notice also settles (see below). |
| `edits` | string | only when set | The id of the earlier message that this one replaces. |
| `withdrawn` | `true` | only when set | This message was replaced by a later edit. Do not deliver it. |
| `blocker` | boolean | always | The sender marked it urgent. |
| `fyi` | `true` | only when set | It does not start a turn and asks for no answer. |
| `notice` | boolean | always | Written by ATM itself about the agent in `from`, not by that agent. |
| `final_text` | boolean | always | What the agent in `from` said at the end of a turn, as opposed to a message it sent with `atm send`. |
| `firing` | object | only when set | A schedule came due: `schedule` (id such as `s3`), `for` (address that gets the answer), `due` (epoch milliseconds), `try` (1 to 3) and sometimes `check`. A scoped channel is never shown such a line. |
| `images` | array of objects | only when not empty | A picture per entry: `number` (the N of its `[Image #N]` label in the body), `media_type`, `bytes`. |
| `at` | number | always | When ATM stored it, in milliseconds since the Unix epoch. |
| `sent_at` | number | only when set | When the person says it was sent, in milliseconds since the Unix epoch, never later than `at`. Agents are shown this time instead of `at`; it does not change the order. |

What to pass on to your person: the lines whose `to` is the person and whose `from` is an agent. The same
stream also shows the person's own messages on their way in (`from` is the person); skip those. Of the lines to
the person:

- `final_text: true` is the agent's answer to the message in `reply_to`.
- `final_text: false` with `notice: false` is a message the agent chose to send, with or without a `reply_to`.
- `notice: true` is ATM saying something about the agent, for example `helper stopped before answering`. Pass it
  on or show it as a status, but do not present it as the agent's words.

A notice can settle several messages at once. When an agent stops while more than one of a sender's messages
is unanswered or not yet taken, ATM writes one notice: `reply_to` names one of those messages and `also_answers`
names the others.
A connector that keeps a list of messages waiting for an answer must clear `reply_to` and every id in
`also_answers`; reading `reply_to` alone leaves the others waiting for ever.

Edits concern messages to an agent only. A sender may replace a message that has not reached its agent yet: the
replacement is a new line with `edits` naming the old id. The old message is not printed again: `withdrawn` is
set on it where it is stored, so it reads `withdrawn: true` only in a later reading of the same range. A reader
that follows, or resumes with `--after`, has already passed it and must act on the `edits` line itself.

### Into ATM: `atm send`

```sh
printf '%s' "$TEXT" | atm send --as @ada --sent-at 1765480000000 -- helper
printf '%s' "$TEXT" | atm send --as @ada --reply-to m17
```

- `--as @ada` sends as that listed person. Without it the message is from the caller itself, which a scoped
  channel may not do.
- The recipient is one agent id, or `--reply-to ID` and no name: the message then goes to the other side of that
  message and is stored as its follow-up.
- The text is read from standard input when no text argument is given. Use that for anything a remote person
  typed, so that no shell reads it. Line ends at the very end are dropped. An empty text and a text over
  262144 bytes are refused.
- `--sent-at EPOCH_MS` is optional: the time the person sent it, if the other service knows. ATM does not
  check it beyond never letting it be later than the time of storing, so a sender can make a message look older
  than it is. The order of messages and `at` are not affected.
- On success it exits 0 and the first word on standard output is the new message's id (`m18 sent to helper`).
  Any other exit status means nothing was stored; the reason is on standard error, and its wording is not part
  of the contract.
- A listed person's one-line text starting with `/` is delivered as plain text. Only the owner's own is run as
  a harness command.

A connector must not use `--blocker`, `--wait`, `--fyi` or `--edits` on a person's behalf unless it knows what
they do; they are outside this contract.

### People and reach

A person a connector speaks for must be listed first, by the owner (a scoped channel cannot do this):

```sh
atm person add ada --reach helper     # repeat --reach for more agents; this replaces her reach
atm person list
atm person remove ada
```

Reach works both ways and ATM enforces it: `@ada` can message only the agents in her reach, and only they can
message her. A send outside it is refused.

### Known gaps in contract 1

- **Attachments.** A line says which pictures a message has (`images`) and a body can hold `[file] /path` lines,
  but no command in this contract fetches the bytes, and none sends a picture. A connector passes on text only.
- **Groups** are not built.

Handle `SIGTERM` and shut down cleanly within 10 seconds; after that, `atmd` kills remaining processes. Unless you stop the channel, `atmd` restarts it after any exit, with backoff. Write logs to stdout or stderr. `atm channel show relay` shows recent output, and `atm channel list` shows the last log line when the channel is not running.

## A small example

[`echo/echo.py`](echo/echo.py) is a complete connector in about 100 lines of Python with no dependencies. It
stands for one person and sends back, as that person, whatever an agent sends them. It shows the whole shape
of a connector built on contract 1: follow `atm history --json`, pick the lines meant for your person, bring
text in with `atm send --as`, and keep your place with `--after` so a restart reads on where it stopped. It
saves its place before it handles a message, so nothing is ever sent twice; the price is that a message whose
send fails, or that was in hand when the connector was killed, is skipped. A connector that must not lose a
message has to save its place after the send instead and make sure the other side can tell a repeat. To try
it with an agent called `helper`:

```sh
atm person add ada --reach helper
```

```toml
[[channel]]
name = "echo"
command = "/usr/bin/python3"
args = ["/absolute/path/to/echo.py", "ada", "/absolute/path/to/echo.cursor"]
people = ["ada"]
```

```sh
atm channel start echo
atm send helper 'Send the word ping to @ada with atm send, then tell me what came back.'
atm channel show echo        # its log says which message it echoed
```

To build your own, replace the line that sends the echo with a call to your service, and bring that service's
incoming messages in with the same `atm send --as`. Keep the `people` line: it is what holds the connector to
its people if it has a bug or is fed text that steers it.

See [atm-wa](atm-wa/README.md) for a full bridge to a real service. It runs without a `people` line, as the
owner, because it also adds people and relays the owner's own messages.

## Settings a channel may read

A channel may read these tables from ATM's `config.toml`:

- `[transcribe]`: `url` (required), `language` and `model`.
- `[speak]`: `url` (required, with the same rules as `[transcribe]`'s) and `voices`, an optional array of
  voice names exactly as the speech server lists them, for example `["calm", "teacher-2"]`. A name uses
  lowercase letters, digits and `-`. `default` is always allowed and need not be listed. An optional `voice`,
  with the same name rules, is the voice for any seat that hasn't chosen one; a channel falls back to `default`
  if the server doesn't list it. Speech is requested with a POST to `{url}/v1/audio/speech` naming one voice.

Only the owner edits these tables. Use the file selected by `Paths::config()`: `$ATM_CORE_HOME/config.toml` if `ATM_CORE_HOME` is nonempty;
otherwise `$XDG_CONFIG_HOME/atm-core/config.toml` if `XDG_CONFIG_HOME` is absolute, or
`~/.config/atm-core/config.toml`. If that XDG or home config is missing, fall back to the state folder's
`config.toml` (`~/.local/state/atm-core/config.toml`) if it exists.

Updates only add keys; a rename or removal is announced in advance. Ignore keys you don't recognize.
