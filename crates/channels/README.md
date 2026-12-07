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

Use the `atm` CLI to exchange messages. Replace `@PERSON` with a person listed by `atm person list` and `AGENT` with the agent's ID:

- **Into ATM:** `atm send --as @PERSON --sent-at EPOCH_MS AGENT -- TEXT`. Omit `--sent-at` if the original send time is unknown. Pass the incoming text as one argument rather than interpolating it into a shell command.
- **Out of ATM:** `atm history --follow --json -- @PERSON AGENT`. This includes both directions: forward only messages with `from` equal to the agent and `to` equal to the person. It replays up to 50 recent messages before following new ones; deduplicate by `id` if reconnecting.

History prints one JSON object per line. Adding a new optional field keeps `v`; renaming, removing, or changing the meaning or type of a field bumps `v`.

| Field | Meaning |
| --- | --- |
| `v` | Format version (currently `1`). |
| `id`, `reply_to` | Message ID such as `m17`; ID of the message it answers, or `null`. |
| `from`, `to`, `body` | Sender and recipient addresses (strings such as `reviewer` or `@relay-user`) and message text. |
| `at` | Arrival time in milliseconds since the Unix epoch. |
| `sent_at` | If present, the original send time in milliseconds since the Unix epoch, capped at `at`. Shown in the agent’s message header instead of `at`; does not change history order. |
| `blocker`, `notice`, `final_text` | Booleans marking a blocker, a daemon notice, or text from the end of a turn. |
| `edits`, `withdrawn` | If present, the ID the message replaces, or `true` if this message was superseded, respectively. |
| `firing` | If present, a scheduled wake-up with `schedule`, `for`, `due` (epoch milliseconds), and `try` (attempt number). |
| `images` | If present, image metadata (`number`, `media_type`, and `bytes` for each image). |

Handle `SIGTERM` and shut down cleanly within 10 seconds; after that, `atmd` kills remaining processes. Unless you stop the channel, `atmd` restarts it after any exit, with backoff. Write logs to stdout or stderr. `atm channel show relay` shows recent output, and `atm channel list` shows the last log line when the channel is not running.

See [atm-wa](atm-wa/README.md) for a worked example.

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
