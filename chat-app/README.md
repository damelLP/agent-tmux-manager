# ATM Phone Chat

A tailnet-only bridge and [responsive web app](web/README.md) for reading and
replying to ATM messages on phones and desktops.

## Build and run

On a Unix host with Rust 1.88 or newer:

```sh
cargo build --locked --manifest-path chat-app/bridge/Cargo.toml
chat-app/bridge/target/debug/atm-chat-bridge \
  --socket "$ATMD_SOCKET" --owner-login "$TAILSCALE_LOGIN" \
  --public-origin "$TAILNET_HTTPS_ORIGIN"
```

Set `ATMD_SOCKET` to the daemon's Unix socket path. Set `TAILSCALE_LOGIN` to
its operator's Tailscale login, and `TAILNET_HTTPS_ORIGIN` to the tailnet HTTPS
origin (lowercase host, no trailing slash; omit the port for 443). The login
flag is visible locally in the process list. The loopback port defaults to
8765; change it with `--port`. Run the foreground `tailscale serve` command
printed by the bridge, then open the printed tailnet URL. Do not use Funnel.
With an IPv4 address as the public origin’s host, the bridge starts but leaves link previews off even with `--previews-dir`.

[Build the web client](web/README.md#build-and-try-it-locally), then pass
`--page-dir chat-app/web/dist` from the repo root, or place `web/dist` beside
the bridge executable. With no `--page-dir` and no adjacent `web/dist`, the
bridge serves a placeholder. Restart the bridge after changing the build:
it [loads assets at startup](bridge/src/assets.rs).

## Using chat

### Message actions and threads

Touch and hold the message body, or right-click it. Links and text selection
that has already started keep their native behavior
([gestures](web/src/post-press.ts)). With a keyboard, tab to **Message actions**
and press Enter, or press Shift+F10 on the focused message or its action button.
In the [menu](web/src/view.ts), **Copy text** copies the body only. Depending
on the message and your access, you can reply in thread, react, or
[edit or remove your own posts](web/src/state.ts). **Remove** asks for
confirmation and leaves a removed line. Existing reaction chips stay on the
message.

Adjacent messages from the same sender can share a
[header](web/src/message-group.ts) with an initials avatar, name, and time.
Tap the reply-count line, for example **3 replies · last reply 5m**, to open
the thread. If the last-reply time is missing or invalid, the line shows just
the count ([group and thread tests](web/test/local/message-group.browser.mjs)).

### File previews and image paste

In a connected composer, paste an image or file just as you would attach it
with **+ → Photos** or **Files**. Pasted images go through Photos (resize and
encode as JPEG); other pasted files keep their original bytes. Text in a mixed
paste is inserted normally, while a files-only paste keeps the draft text and
selection intact. Pasting and picking share the same strip and limits: eight
files, up to 32 MiB per prepared file. Uploads start only on **Send** and need a
bridge with `--files-dir` configured
([composer](web/src/view.ts), [file preparation](web/src/photos.ts),
[send](web/src/session.ts), [bridge flags](bridge/src/main.rs)).

Open a `.md` attachment (any case) from its file chip to see the same limited
[Markdown formatting](web/src/markup.ts) used in chat, if the file is served as
plain text and is at most 256 KiB. HTML tags and Markdown images are not
rendered. Other previewable text is shown literally. The bridge serves Markdown
as plain text under configured `--serve-root` directories; Markdown uploaded
from the composer and HTML files download instead. If an open preview fails,
use the download link in the viewer ([file reader](web/src/photos.ts),
[bridge media types](bridge/src/files.rs), [preview tests](web/test/local/attachment-chip.browser.mjs)).

### Send queue and Not sent

Text-only posts and replies in writable conversations can be queued offline.
The composer clears only after the [queue](web/src/cache.ts) saves the text in
this browser profile; if saving fails, the draft stays put. The
[visible tab holding the queue](web/src/main.ts) sends in order per conversation
when connected, reusing the original send key for uncertain sends. An
inconclusive reply-root check (for example, a daemon timeout) backs off and
retries without letting later text in that conversation pass it. A confirmed
missing root or a destination that's no longer writable is marked **Not sent**,
so later sends can proceed ([send and retry logic](web/src/session.ts)).

On a **Not sent** row in the conversation, open **Message actions** for
**Retry** (moves it to the end of the queue) or **Delete** (local only). On Home,
expand **1 message not sent** or **N messages not sent** to find every parked
text with its destination, even if you can no longer open that conversation.
The menu there offers **Copy text** and **Delete**, not Retry
([recovery tests](web/test/local/outbox-actions.browser.mjs), [queue actions](web/src/session.ts)).

Messages with attachments still send online, outside the text queue. They can
arrive before waiting text; if a file send is uncertain, use the composer's
**Retry** yourself ([file-send tests](web/test/local/outbox.browser.mjs)). The
queue and separate display cache are stored unencrypted in the browser.
Clearing site data removes both, including unsent text
([browser storage](web/src/main.ts), [cache](web/src/cache.ts)).

### Notifications and Settings

From Home, choose **You → Settings**. With the HTTPS web app in a browser
that supports FCM Web Push, tap **Notifications: Off** to opt in and grant
permission when asked, or **Notifications: On** to turn it off
([Settings](web/index.html), [notification control](web/src/pwa.ts)). The bridge
must be started with `--notify-dir` pointing to a private directory (mode 0700)
outside any served roots. It keeps one subscription; enabling another phone
replaces it ([bridge flags](bridge/src/main.rs), [notification state](bridge/src/notify/mod.rs),
[directory checks](bridge/src/notify/store.rs)).

The bridge watches for incoming DMs, project posts that mention `@owner`, and
new decision requests, even when the app has no open tab. Own posts and
ordinary project chatter do not trigger push ([event selection](bridge/src/notify/watch.rs)).
The [FCM wake](bridge/src/notify/push.rs) contains no message text; the phone
fetches a preview over the tailnet. If no preview is available, it shows **New
activity in ATM Chat**. Tap to open the chat or thread, focus the decision on
Home, or go to Home for the generic alert
([service worker](web/src/sw.js), [app routing](web/src/main.ts)).

### Owner-addressed CLI attachments

On Linux, with a sender-side `atm` that supports attachment snapshots, use
`--attach` on `atm post --to owner`, a post with `--tag owner` or a recognized
bare `@owner` mention, or `atm msg send --to owner`. The sender must have an
existing canonical `${XDG_DATA_HOME:-$HOME/.local/share}/atm-chat/shared`
directory (keep it private, mode 0700). On the bridge, enable `--files-dir` and
add exactly that share as a separate `--serve-root`, disjoint from the upload
store and other roots ([post](../src/bin/atm/post.rs), [msg](../src/bin/atm/msg.rs),
[copy setup](../src/bin/atm/post_files.rs), [root configuration](bridge/src/files.rs)).

The CLI copies regular files up to 32 MiB before sending and replaces their
references with paths to the copies. Edits to or deletion of the original
won't change a successful copy. Failed copies warn on stderr and keep the
original reference; files already in the share are left alone. The bridge
still reads only from its configured roots. This does not change old posts:
attach the file again in a new owner-addressed post to share a snapshot
([copy behavior](../tests/attachment_copy.rs), [bridge read test](bridge/tests/bridge.rs)).

To enable shared sidebar sections, provision an existing `0700` directory
owned by the bridge user (for example, `install -d -m 0700 "$CHAT_SECTIONS_DIR"`),
then add `--sections-dir "$CHAT_SECTIONS_DIR"` to the bridge command. Use an
absolute, canonical path under trusted parent directories, separate from the
page, upload, serve, notification and Dashboard roots. Use one bridge per
directory. Stop the bridge before replacing or restoring the sections directory: the
lock is on the directory inode, not its pathname. Sections do not require
push notifications. To roll back to the flat sidebar, omit the flag and leave
the private section state intact. An invalid directory or state disables
section editing, not ordinary chat.

## Boundaries

The bridge listens only on `127.0.0.1`. It trusts the identity header only
because the intended remote entry point is Tailscale Serve. Local processes
can supply headers directly; don't put another proxy in front or run this on
a host with untrusted local users. Each request requires the configured login;
a WebSocket upgrade also requires the configured HTTPS `Origin`.

Forwarded calls run with owner scope. The bridge permits `channel.list`,
`channel.history`, `channel.post`, `channel.seen`, `channel.edit`,
`channel.remove`, `channel.react`, `decision.list`, `decision.resolve`,
`decision.withdraw`, `org.tree`, and `agent.list`. Watch accepts exactly
`["channel.", "decision.", "msg."]` in that order. Other RPCs, including the
legacy `msg.*` methods and pane controls, are not available through the
bridge ([WebSocket policy](bridge/src/policy.rs)). The native CLI is unchanged.

These routes exist only when the bridge is started with the flag shown:

- `POST /upload?name=<file name>` (`--files-dir`) stores one file of up to
  32 MiB in the files directory; it also requires the `Origin`.
- `GET /file?p=<absolute path>` (`--files-dir`) returns one file of up to
  32 MiB from the files directory or a `--serve-root`; below that directory,
  a path component that starts with a dot is refused.
- `/notify/subscription` and `/notify/latest` (`--notify-dir`) read and
  change the stored push subscription and return the latest notification;
  changing the subscription also requires the `Origin`.

The WebSocket uses one text message per daemon JSON record without its
terminating newline. The web client should send an ATM protocol `ping` about
every 60 seconds during inactivity: the bridge has a 300-second read-idle
limit on each side. Reconnect and catch up after a disconnect.

`GET /health` requires the configured login. It returns HTTP 200 and uncached
JSON: `{"bridge":"ok","daemon":"up","protocol":"1.1"}` (or `"daemon":"down"`).
`up` means the configured Unix socket accepted a connection, not that a
protocol session or any RPC is ready. A refused identity returns HTTP 403
`{"error":"identity"}` without dialing. On `/ws`, a valid login with a
refused Origin returns HTTP 403 `{"error":"origin"}` even without an upgrade.

After an upgrade, the bridge attempts these WebSocket closes:

| Condition | Code | Reason |
|---|---:|---|
| Cannot dial the Unix socket | 1011 | `daemon unavailable` |
| Unix connection fails after dialing | 1011 | `daemon disconnected` |
| No client `Connect` within 10 seconds of a successful daemon dial | 1001 | `idle timeout` |
| No first daemon reply within 10 seconds after forwarding `Connect` | 1001 | `idle timeout` |
| Either side is read-idle for 300 seconds in steady state | 1001 | `idle timeout` |

A daemon that accepts the connection but stays silent after `Connect` times
out; that is not a disconnect. A broken transport may not deliver a Close
frame. Probe `/health` to check whether a reachable bridge can still reach
atmd before reconnecting.

## Dashboard (optional)

Supply `--dashboard-dir` to enable static, owner-only channel snapshots. It
must be a real canonical directory separate from app assets, notifications,
sidebar sections, and all upload or download roots. A conflict prevents bridge
startup before it reads app assets or initializes writable stores. Provision it
on a dedicated local filesystem limited to 16 MiB and 512 inodes, including
staging and junk; no nested mounts or aliases. The bridge only reads it. Protect the root,
channel folders and `catalog.json` from writers; grant agents write access
only to registered drop slots. There is no per-page approval or publish RPC.

Example `catalog.json` (use the actual channel ID):

```json
{"channels":[{"id":"demo","folder":"demo","publishers":[{"slot":"build5","by":"demo/build-5"}]}]}
```

`by` is configured slot credit, not a verified agent identity. Distinct OS
principals and enforced permissions are needed to prevent cross-slot writes;
agents sharing a UID can write as that UID. This uses the existing trusted
local host boundary, not a new authentication scheme.

A publisher writes a dotfile in `demo/build5/`, then renames it there to a
final name such as `build5--status.page`. Its first line is UTF-8 JSON (for
example `{"title":"Build status","updated_at":1795467600000}`); after the
newline comes the UTF-8 HTML. The timestamp is Unix milliseconds. An optional
`preview` contains up to four short text labels with `tone` (`done`, `active`,
`neutral`) and an optional integer `percent` from 0 to 100. CSS, inline SVG
and embedded image data are allowed. Pages may not contain hyperlinks or
MathML: hovering over or tapping a link can connect to its host even when
navigation is blocked. The bridge rejects the whole snapshot if a page contains
`<link` or `<math`, or `<a` or `<area` followed by ASCII whitespace, `/` or `>`.
This byte check ignores ASCII case and applies even in comments and examples.
Use inline styles instead of link elements. Page responses send
`X-DNS-Prefetch-Control: off`; the content policy denies network asset loads.
Pages open in a script-free sandbox without forms, plugins, or top navigation.
Ordinary HTML attachments still download. Scripted dashboards would need a
separate isolation design and owner approval.

Replace by renaming a new bundle over the same ID, and withdraw by deleting
the final file; don't edit it in place. The bridge checks for changes every
five seconds and swaps a validated snapshot, without restarting. The browser
loads the current list on entry or Refresh. Withdrawal stops fresh loads on
the next scan; it doesn't close a document already open on a device. Bad
inputs withhold the catalogue rather than publishing partial data. The map is
limited to 64 KiB, a manifest to 4 KiB, a page to 256 KiB, and the snapshot to
20 pages per channel, 64 total and 8 MiB of HTML. Map edits require restart.

## Check

Run `chat-app/check.sh` for formatting, linting, and tests against a sealed
checkout-built `atmd`. From a separate checkout of `chat-app`, set
`ATM_CHAT_TEST_ATMD` to the absolute path of a compatible `atmd` executable
and run `./check.sh`. No running daemon or Tailscale configuration is needed
for the tests.
