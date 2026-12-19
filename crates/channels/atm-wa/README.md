# atm-wa

Forward direct WhatsApp texts from the owner and registered people to their ATM assistants, and relay replies to the right WhatsApp chat. Pair and manage people from your own shell, not from an agent pane: ATM uses the calling process to identify the sender.

## Install and configure

On Linux, with current stable Rust, a C build toolchain, and CMake, run from the ATM repository root:

```sh
cargo install --locked --path crates/channels/atm-wa
```

Create a local `config.toml` (do not commit it):

```toml
bot_number = "BOT_DIGITS"
owner = "OWNER_DIGITS"
owner_address = "@owner"
agent = "helper"
state_dir = "./state"
atm = "atm"
```

Use the full international WhatsApp numbers, including the country codes. An optional leading `+` and spaces are stripped. `bot_number` is the WhatsApp account you will link. `owner` is the separate WhatsApp account that texts the bridge and receives replies in your own thread. Existing owner-only configs with `allow = ["OWNER_DIGITS"]` still work. Set `owner_address` to your ATM person address (`@` followed by your login) and `agent` to the default ATM agent ID. A bare `atm` command name is looked up on `PATH`. If `atm` contains a `/`, it is treated as a path. Relative paths in `atm` and `state_dir` are resolved from the folder containing `config.toml`, not from the working directory.

## Add or remove people

From your own terminal, using the same config as the bridge:

```sh
atm-wa person add NAME NUMBER [--agent ID] --config config.toml
atm-wa person remove NAME --config config.toml
```

Use the ATM name without `@` and the full international WhatsApp number. Names start with an ASCII letter or digit and are up to 64 characters, using only ASCII letters, digits, `.`, `_`, and `-`. The commands first update ATM and only then change the `[people]` mapping in your config. If no `--config` is supplied, they use `config.toml` in the current directory. They leave unrelated TOML formatting and comments alone. Adding the same name with a different number replaces its mapping; a number cannot belong to two people.

The bridge picks up changes without a restart. If a reload fails, it logs a warning and keeps the last valid mappings. Each person has a separate thread with their assistant. The agent can message them first, once their number is mapped. Removing a person stops routing to or from their number without deleting their ATM thread. Unknown numbers receive nothing. When the bridge ignores a direct message from an unmapped sender that it would otherwise relay, it posts a notice in the owner's WhatsApp chat, at most once per sender per local calendar day. The notice never includes the original message: it shows only the last three digits of the number, or says “unknown sender” if no phone number is available.

## Give someone their own assistant

People use `agent` unless you give them an override. Use the CLI to switch a registered person (or the owner, using their login without `@`) without restarting the bridge:

```sh
atm-wa person set friend --agent reviewer --config config.toml
atm-wa person set friend --agent default --config config.toml
```

To set an assistant when registering someone, use `person add NAME NUMBER --agent ID`. Without `--agent`, `add` keeps an existing override. These commands update the config and replace a guest's ATM reach with the selected agent. For example:

```toml
[agents]
friend = "reviewer"
```

If you edit `[agents]` by hand, also run `atm person add NAME --reach AGENT` for each changed guest; the owner needs no reach entry.

Only the affected reply follower restarts. The new thread starts at its current tip, so switching back to a former assistant does not replay replies from the time away. Changing the top-level default `agent` requires a bridge restart; update reach for guests who use it.

## Disappearing chats

The bridge forwards texts from disappearing chats, including link previews. Forwarded texts stay in the agent's ATM history after the WhatsApp chat timer expires. The bridge does not forward view-once text.

## Receive voice notes

To transcribe direct push-to-talk voice notes from the owner and registered people, install `curl`, then add a `[transcribe]` table to **ATM's** `config.toml`, not the config passed to `atm-wa --config`, and restart the bridge:

```toml
[transcribe]
url = "https://whisper.example:8787"
language = "en"           # optional
model = "whisper-1"       # optional; use a model your server supports
```

The bridge uses the same file lookup as ATM chat: `$ATM_CORE_HOME/config.toml` if that override is nonempty; otherwise `$XDG_CONFIG_HOME/atm-core/config.toml` if `XDG_CONFIG_HOME` is absolute, or `~/.config/atm-core/config.toml`. If the preferred file is missing and no `ATM_CORE_HOME` override is set, it falls back to `~/.local/state/atm-core/config.toml`. The bridge ignores any `transcribe` entry in its own config and logs a warning at startup; remove that entry and configure the table in ATM's config instead.

Use the HTTP or HTTPS base URL of an OpenAI-compatible transcription server, without credentials, a query, or a fragment. The bridge uses `curl` to send Ogg/Opus audio to that server's `/v1/audio/transcriptions` endpoint without saving audio to disk. If the file or `[transcribe]` table is missing, unreadable, or invalid, the bridge logs why at startup and continues to relay texts with voice notes off. Settings changes require a restart.

Agents see `[voice note 0:11] Transcript text`, or `[voice note 0:11, could not transcribe]` if the download or transcription fails. Incoming messages wait for the request to finish so voice notes and texts stay in order. Other audio files, view-once voice notes, and groups are always ignored.

## Files

Direct attachments from mapped senders go to ATM with their captions. WhatsApp documents, including pictures sent as documents, use `atm send --attach-file` and are not subject to ATM’s picture limits. Photos use `--attach`, with the usual picture limits. View-once images are ignored. To send a file back, put `[file] ~/work/report.pdf` on its own line. ATM checks that `atm history file` requests a path named on the reply and allowed by the sender’s folders. The bridge stages each transfer privately in its own state, removes temporary copies when done, and clears abandoned copies when it starts. It does not access seat folders.

MP3, M4A, and AAC play inline as ordinary audio; Ogg Opus (`.ogg` or `.opus`) arrives as a voice note. The bridge does not convert audio: use Opus inside the Ogg container for voice notes. Other files, including WAV and FLAC, arrive as documents. WhatsApp gets the remaining text first, then the attachments in order, with a brief notice for any file that fails. A live call speaks only the text; eligible files still go to the chat.

## Polls

In a WhatsApp reply, put `[poll] Question` on its own line, immediately followed by 2–12 distinct `- Option` lines. The bridge sends a single-choice poll; text goes first, then polls and files in the order written. Malformed poll blocks stay text. During a call, eligible polls go to the chat and are not spoken.

The agent receives `[poll vote] Question: Option` when that person votes or changes their choice, or `[poll vote] Question: (vote removed)` when they withdraw it. Votes count only for polls this bridge sent in the same mapped thread.

## Calls (experimental)

Set `calls = true` at the top level of atm-wa's config and restart. By default the bridge does not answer calls. It answers only one-to-one audio calls from `owner`; other calls are left ringing.

With calls enabled, `barge_in` defaults to `true` and `call_filler` defaults to `false`. Talking over the bridge can interrupt a spoken reply or a short filler clip. The bridge tries to reject its own echoed audio before interrupting. A caller who resumes before delivery may be combined with the earlier audio; after delivery, the next message can be marked as a continuation. Set `call_filler = true` to opt in to filler: the bridge warms neutral clips in the selected voice at call start, skips them when a real reply is ready, and does not repeat the same clip twice in a row. Set `barge_in = false` to restore half-duplex calls and disable filler. Restart the bridge after changing either key.

Start talking when the call connects. A pause of about 0.8 seconds ends your turn. The bridge sends that piece as an in-memory WAV to `[transcribe]`, and the agent receives `[call] Transcript text`. Replies are spoken in order; wait for a reply to finish before speaking again. A low tone means the bridge couldn't relay or speak something. If you just spoke, repeat what you said: transcription may have failed, or the bridge may have mistaken your interruption for its own echo. If speech failed, the reply can fall back to WhatsApp text under the routing rule below. Hang up when done. The agent receives `[call ended m:ss]`, and replies go back to text.

Add `[speak]` to **ATM's** `config.toml`, next to `[transcribe]`, and restart:

```toml
[speak]
url = "https://speech.example"
# voice = "clear-voice"  # optional: a voice listed by your speech server
```

Use the HTTP or HTTPS base URL of the speech server, with the same URL rules as `[transcribe]`. Calls request Ogg/Opus from `/v1/audio/speech`. The bridge can play a short opening clause while preparing the rest of the reply, and splits long replies into smaller speech requests. On each call the bridge reads the routed agent’s seat voice via `atm seat show AGENT --json`. It prefers that voice, then `[speak].voice`, then `default`. Named voices must appear in the speech server’s `/health` list; the built-in `default` never needs a check. Changing a seat voice takes effect on the next call without restarting. The optional `voices` list does not change this selection. Missing or invalid `[speak]` leaves the bridge running and uses the text fallback. libopus is built from bundled source; no system libopus package is needed.

### Measure call latency without a phone

The call log emits one `turn_timing` line per detected utterance. Milliseconds are relative to the last incoming frame above the speech gate, before the VAD pause and hangover. A transcript may come back before the pause is confirmed. `first_frame_ms` measures handoff to the SDK, not when the caller hears it. Missing milestones show `-` (for example, a turn with no matching agent reply). The line contains no call text or identities.

From a standalone export of `crates/channels/atm-wa`, run the ignored benchmark with the base URLs of test services:

```sh
ATM_WA_WHISPER_URL=https://whisper.example \
ATM_WA_SPEECH_URL=https://speech.example \
cargo test --locked -- --ignored scripted_call
```

It plays a prerecorded synthetic utterance through two in-process Opus endpoints and prints medians over 10 turns, including how much Whisper work overlapped the VAD pause. The peer table shows the first and last audible frames relative to fixture end, estimated silence at chunk joins, and the initial wait plus all pauses of at least 100 ms (including pauses within a chunk). A dash means a join could not be distinguished from nearby pauses; the all-pauses total still counts those pauses. Join medians show the number of turns with an estimate (`n`). The test counts 20 ms frames below a fixed benchmark detector, not time judged silent by a listener. It uses the real transcription and speech APIs, but a fake agent, no phone, no WhatsApp account, and no ATM config. The fixture is English; use `ATM_WA_WHISPER_MODEL` to choose a model if the server requires one. Set `ATM_WA_SPEECH_VOICE` to a supported voice (default `default`). Set `ATM_WA_AGENT_DELAY_MS` to simulate agent time (default `0`), or `ATM_WA_PLAYOUT_WAV` to save the recorded peer playout. Peer timings model the synthetic wire path, not a real phone or network.

## Let the agent update the WhatsApp profile

Optionally set `account_dir = "/absolute/path/to/profile-requests"` in `config.toml` and restart the bridge. For an unboxed bridge, create that directory inside the agent's own folder. For a [boxed bridge](../../../README.md#box-a-bridge), it must be inside the channel's `folder`, for example `<folder>/account`. It must be a real directory, not a symlink. Without this setting the bridge does not watch for profile updates.

The agent can put `name.txt` (display name), `about.txt` (About), or `picture.jpg` (profile picture) in that directory. To avoid a partial read, write to another filename first, then rename it to the request filename. Use UTF-8 text of up to 500 characters, or a JPEG up to 5 MB and 4096 × 4096 pixels. Prepare a square JPEG (640 × 640 pixels recommended); the bridge re-encodes it as a baseline JPEG, stripping comments and metadata without cropping or resizing. A `picture.png` request is rejected with `use JPEG`. Other files are ignored.

While connected, the bridge checks every few seconds. It moves each processed request, including rejected inputs, to `done/` with a timestamp and appends an `ok` or `error` line to `result.txt`. A picture refused by WhatsApp includes the server's code and any reason it returned. Read the line before resubmitting a failed request. Only the linked account's display name, About, and picture can be changed this way.

## Pair and run

From a plain terminal, outside tmux, run:

```sh
atm-wa pair --config config.toml
```

On the phone for `bot_number`, open **WhatsApp → Linked Devices → Link a Device** and scan the terminal QR. Pairing requires a TTY. After the QR is accepted, wait for the companion's first login (which normally reconnects); pairing only prints success and exits after login and number verification. The configured state directory is created with permissions `0700`; its parent must exist. `session.db` is a login: never log, copy, or commit it. If pairing stops before WhatsApp confirms the link (including on Ctrl-C or SIGTERM), the bridge removes the unfinished local session so you can retry. If a bridge device appeared on the phone, unlink it there before retrying. If the state directory already holds a session or WhatsApp confirmed a link to the wrong number, unlink the bridge device on the phone, then delete the configured state directory before pairing again.

Only one `run` or `pair` can use a state directory at a time. If the session is in use, stop the other bridge before retrying. Do not remove `session.lock` while a bridge is running.

Start ATM and the target agent, then run the bridge in your own shell:

```sh
atm-wa run --config config.toml
```

Send a direct text from `owner` to `bot_number` and check that the agent receives it from your ATM person address. To also send an agent message to WhatsApp, put `[whatsapp]` on its own line. The bridge strips the tag; it works with `[file]` and `[poll]`. Without the tag, only replies that answer a message the bridge recorded from WhatsApp go back there. A grouped stop notice goes back if it answers any such message, even when its primary reply points to ATM chat. Everything else stays in ATM chat. Live call replies are still spoken, not duplicated as text.

On reconnect, the bridge forwards texts queued by WhatsApp without importing old chat history. ATM shows the original WhatsApp send time in the agent's message header. If an older `atm` does not accept `--sent-at`, the bridge retries once without it and marks texts more than two minutes old `[sent HH:MM, delivered late]` in local time, including the date for an earlier day. The bridge remembers the last 512 forwarded WhatsApp message IDs in the state directory to suppress redelivery across restarts. The bridge stays in the foreground. Ctrl-C (or SIGTERM) stops it and flushes WhatsApp state. The bridge logs WhatsApp disconnects and reconnects automatically. Replies already received from ATM wait for a WhatsApp connection.

To let `atmd` supervise the bridge, stop the manual `run`, then add this entry to ATM's [`~/.config/atm-core/config.toml`](../../../README.md#chat-channels). The old `~/.local/state/atm-core/config.toml` still works for now if the new file is missing. Replace the paths with the absolute paths to the installed executable and the bridge's own config file.

```toml
[[channel]]
name = "whatsapp"
command = "/absolute/path/to/atm-wa"
args = ["run", "--config", "/absolute/path/to/config.toml"]
```

Run `atm channel start whatsapp`. To isolate the bridge's filesystem, see [Box a bridge](../../../README.md#box-a-bridge). Use `atm channel stop whatsapp` before pairing manually from your own terminal, outside the box.

If WhatsApp logs the device out, the bridge exits non-zero and reports that it needs pairing. For the supervised `whatsapp` channel, copy the printed commands to stop the channel, pair with the absolute config path, and start the channel again. An explicit `pair` replaces the revoked session while keeping delivery history and dedupe state. The bridge continues reporting that pairing is needed until pairing succeeds.

A new mapping or a changed assistant starts after the latest message in its ATM thread. Delivery cursors are scoped to the person and agent. The first run after upgrading moves old cursors for people still using the default agent, so outstanding replies can be delivered. If you also want to change the default `agent`, upgrade and run the bridge with the old default first. On restart with the same route, the bridge replays missed replies from the most recent 50 ATM messages in that conversation. Older replies may be missed. If an ATM history follower exits, the bridge restarts it after a short backoff without requeuing replies already waiting for WhatsApp. A send interrupted before the cursor is saved may be delivered twice.

Incoming texts from the owner are retried to ATM for up to 30 seconds. A failed or refused guest send is logged and dropped, except for the compatibility retry when `--sent-at` is unknown. If the bridge stops after ATM accepts a text but before saving its ID, a redelivery may reach ATM twice.
