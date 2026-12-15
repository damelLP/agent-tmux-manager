# atm

atm starts and stops coding agents through its daemon, `atmd`, and lets you message them. `atm chat` is the
terminal client: one tmux window with the running agents, the selected agent's profile, your conversation,
and its trace.

## Quickstart

Allow about five minutes on x86_64 Linux (Ubuntu or current Arch) if you already have a Claude subscription,
not counting package upgrades or AppArmor setup. Commands with `sudo` need administrator access.
Start in a host terminal as your normal user, not in a Flatpak terminal or a container.
No Claude account? Do steps 1 and 2, then jump to [Quickstart without Claude](#quickstart-without-claude).

1. **Install the dependencies.** On Ubuntu:

   ```sh
   sudo apt update && sudo apt install -y bubblewrap tmux curl ca-certificates
   ```

   On Arch (this upgrades the whole system):

   ```sh
   sudo pacman -Syu --needed bubblewrap tmux curl ca-certificates
   ```

   Check the Bubblewrap binary the daemon uses by default, and tmux:

   ```sh
   /usr/bin/bwrap --help | grep -E -- '--(ro-)?bind-fd '
   tmux -V
   ```

   Look for both `--bind-fd` and `--ro-bind-fd`, then a tmux version. The flags first appeared upstream in
   [Bubblewrap 0.10](https://github.com/containers/bubblewrap/releases/tag/v0.10.0), but updated Ubuntu 22.04 and
   24.04 packages have them too. If either flag is missing on Ubuntu, check that your distro's security updates
   are enabled and install the updated `bubblewrap` package before continuing. The chat steps below were
   tested on tmux 3.2a, 3.4, 3.6 and 3.8.

   On Ubuntu 22.04, the updated package works for seats. Scheduled `--check` commands can't run in the
   default sandbox there: they need a newer Bubblewrap with `--size`.

2. **Install ATM.** The installer should say it installed `atm`, `atmd` and `atm-launcher` in `~/.local/bin`.
   The `export` below handles its PATH warning. Ignore its `Start the daemon` hint until after you install
   and sign in to your harness. For other install methods, see [Install](#install).

   ```sh
   curl -fsSL https://raw.githubusercontent.com/damelLP/agent-tmux-manager/main/scripts/install.sh | bash
   export PATH="$HOME/.local/bin:$PATH"
   ```

3. **Install Claude Code and sign in.** This opens a browser or prints a link. Use your Claude subscription,
   not an API key or Anthropic Console billing. `claude auth status` should show `"loggedIn": true`.

   ```sh
   curl -fsSL https://claude.ai/install.sh | bash
   claude auth login --claudeai
   claude auth status
   ```

   The installer gets the latest release. To choose which harnesses to build from source, see [Install](#install).

4. **Start the daemon.** Use that same terminal so it can find Claude on `PATH`:

   ```sh
   atmd
   ```

   It stays in the foreground and may print nothing. Leave that terminal open while you use ATM.
   In a second terminal, open a tmux session:

   ```sh
   tmux new-session -s atm-chat
   ```

   If you're already in tmux, open a new window instead (`Ctrl-b`, then `c` with the default bindings).
   In the shell inside tmux, check the connection:

   ```sh
   export PATH="$HOME/.local/bin:$PATH"
   atm list
   ```

   The list is empty before you start an agent. As long as the command does not report an error, the daemon is
   ready. To keep finding the commands in new shells, add that `export` line to your shell startup file.
   To keep `atmd` running after logout, see [Run atmd as a user service](#run-atmd-as-a-user-service).

5. **Create and start a seat.** A seat saves the agent's settings; starting it makes the agent appear in
   `atm list`. Use a small folder under your home directory, not your home itself. With the default sandbox,
   a work folder under `/tmp` or `/var/tmp` is refused with a `forbidden mount path` error.

   ```sh
   mkdir -p "$HOME/atm-hello"
   atm seat new hello --harness claude --dir "$HOME/atm-hello"
   atm start --seat hello
   atm list
   ```

   Look for `seat hello created at ...`, then `hello started`, and a `hello` row in the list.

6. **Talk to it.** In the same tmux shell, run `atm chat`. With `hello` selected in the agents list, press `i`,
   type `Say hello in one sentence.`, and press Enter. Your message and the reply appear in the conversation.
   Press Esc to leave the message box (twice if using the Vim input box), then uppercase `J`/`K` to switch to the
   previous/next agent, `?` for keys, or type `:qa` and press Enter to quit chat. The agent and daemon keep
   running. To stop this agent, run `atm stop hello` in the shell.

**If you get stuck:**

- **`atm`, `atmd` or `claude` not found:** `command -v atm atmd claude` should print all three paths. Export the
  `PATH` above in each terminal. If `atmd` was already running, press `Ctrl-C` in its terminal and run it again.
- **`atmd is not running`:** look at the daemon terminal for an error, then run `atmd` there and leave it running.
  In the chat terminal, `atm list` should finish without an error before you continue.
- **Claude asks you to log in, or ATM says `turn ended without an answer (success)`:** run `claude auth status`
  as the same user who runs `atmd`. If it shows `"loggedIn": false`, run `claude auth login --claudeai`, then
  stop the agent if running (`atm stop hello`) and run `atm start --seat hello`.
- **`bwrap: Unknown option --ro-bind-fd`:** update Bubblewrap. On Ubuntu, run
  `sudo apt update && sudo apt install --only-upgrade bubblewrap`, check the flags in step 1, then retry
  `atm start --seat hello`. For a namespace permission error, make sure you're in a host terminal, not a
  Flatpak terminal or a container. On Ubuntu, confirm the distro Bubblewrap package is current and see
  [Ubuntu namespace permission errors](#ubuntu-namespace-permission-errors).

### Quickstart without Claude

The default ATM install already supports these harnesses. Install and sign in to one **before** starting `atmd`:

- **Antigravity CLI:** Follow [Google's CLI install steps](https://antigravity.google/docs/getting-started/#cli),
  then run `agy login` and sign in with your Google account. Check with `agy login --status`.
- **Pi:** [Install Pi](https://github.com/earendil-works/pi), run `pi`, and enter `/login`. Choose a provider you
  have an account or API key for (for example, OpenAI Codex for a ChatGPT account), then exit Pi.
- **Codex:** [Install Codex](https://developers.openai.com/codex/cli), run `codex login`, and sign in with
  ChatGPT. Check with `codex login status`. ATM can start and stop Codex seats, but can't message them yet;
  choose Antigravity or Pi to try `atm send` or `atm chat`.

Start `atmd` as in step 4, with your chosen CLI on `PATH` instead of `claude`. In the second terminal:

```sh
mkdir -p "$HOME/atm-hello"
atm seat new head --harness agy --dir "$HOME/atm-hello"
atm start --seat head
atm send --wait head 'Say hello in one sentence.'
```

For Pi, use `--harness pi`. For Codex, use `--harness codex` and skip `atm send`. The seat uses the
harness's default model unless you pass `--model` (for Pi, see `pi --list-models` after login).
To use chat instead of `atm send`, follow step 6 with `head` selected.

## First run

`atmd` is the background helper that starts agents and delivers messages. A seat is saved settings for an
agent: its name, tools and working folder. By default each running agent is in a **box**. It can use its own
folder and any folders you grant. It can also use its harness login and system tools, but the rest of your
home folder is hidden.

Try this in the terminal where you run `atm`, outside the box. Use `head` from the quickstart, or replace
`head` with `hello` if you followed the Claude steps. You can also ask your setup agent to run these commands
from outside the box.

1. **Check what it can't see.** Ask the seat to run `ls ~/.ssh`. It should report that the folder isn't
   visible. `atm send --wait` prints the reply; in `atm chat` you can type the same request instead.

   ```sh
   atm send --wait head 'Run ls ~/.ssh and tell me what happened.'
   ```

2. **Share a harmless folder.** Make a test folder outside the seat's working folder and grant read-only
   access with `--ro`. When `atm list` shows the seat is idle, stop and start it again to apply the grant.

   ```sh
   mkdir -p "$HOME/atm-share"
   printf 'hello from outside the box\n' > "$HOME/atm-share/note.txt"
   atm seat update head --ro "$HOME/atm-share"
   atm stop head
   atm start --seat head
   ```

3. **Check what it can see now.** Ask the seat to read the note. It should report `hello from outside the box`.

   ```sh
   atm send --wait head 'Read ~/atm-share/note.txt and tell me what it says.'
   ```

When you're done, wait for the seat to be idle and run `atm stop head`. To remove its saved settings too,
run `atm seat rm head`. This leaves the message history and your folders alone.

## Using atm chat

A red number counts unseen messages from an agent and clears after two seconds at the end of its conversation;
the red `new` line marks where those messages began.

The agents list groups seats by lead. A managing seat heads its own section even if it has no lead or
reports; other seats head a section only if agents report to them.
A managing agent can start only seats below it unless it sits in a seat with no lead, and throwaways it starts
are listed under it.

Press `cs` in the list to name the selected agent's section. Submit an empty name to restore the head's seat
name. `atm seat update NAME --section TEXT` does the same.
In Normal mode, press `o` to create an agent in the selected agent's section, or `O` to create a new section.
Name it in the small tmux popup (or in the footer if the popup can't open). Then press Enter to create and
start with the shown defaults, `e` to edit them in a tmux popup (save to create and start), or Escape to cancel.
In Normal mode, press `C` (or run `atm chat new` in a shell) to start a boxed quick chat with its message box open.
What you type while the quick chat starts is kept in its message box, ready for you to send.
The agent is named `quick-N` and gets its own `~/atm-quick/quick-N` folder. It can read system files such as
`/etc` and `/var/log` and write only in that folder; it cannot see your home folder, running processes or services.
Quitting `atm chat new` leaves the agent running. Stop it with `dd` in the agents list or `atm stop quick-N`
from a shell.
`w` opens the list of [panes of your own](#panes-of-your-own).
Press `u` in the agents pane to see subscription usage by login; `r` refreshes it and any other key closes it.
In the talk pane, press `/` to search the text as shown in the open conversation (case ignored), `n` and `N` to
step to older and newer matches (loading earlier messages as needed), and Esc to end the search. Press `f` in any
pane (or `/` outside talk) to jump to an agent by name.
In the message box, type `:name`; Enter takes the picked emoji and Tab picks the next (plain emoji only).
To write a name itself, put a backtick straight before its colon (`` `:tada:` ``).
A draft that is only `/model` or `/effort` is not sent: Enter opens a tmux popup listing what the agent's seat
can be given, with its current choice marked. `j`/`k` or the arrows move, Enter picks, and Esc or `q` closes it
with no change. The pick is saved to the seat. Where the running agent takes the command in its session (Claude
today), the chat also sends it `/model NAME` or `/effort LEVEL`, so the pick applies at once; otherwise it
applies at the agent's next start. Any other draft, such as `/model NAME` or `/clear`, is sent as before.

Press `a` in the agents or profile pane to choose the selected agent's skills and MCP servers in a tmux popup.
Each row has a mark: `[x]` on, `[ ]` off, `[=]` always on (the seat's own, or one every seat gets), `[!]` named
in the seat file but found in no atm folder, and `[-]` installed in the seat's harness, which atm lists but
cannot give to a seat yet. `j`/`k` or the arrows move, `g` and `G` go to the first and last row, Space ticks
or unticks, `/` filters by name, description or source, Enter saves, and Esc or `q` closes with no change.
The picker only chooses: installing a skill or an MCP server stays with the harness's own tools. What you save
applies at the agent's next start. A seat cannot start while its file names something found nowhere, so Enter
does not save while a `[!]` row is still ticked: untick it first.

`atm help` lists the commands. `atm list` shows reported context token counts to people and managing agents,
and `atm me` shows an agent its own count, window, and percentage.

## Reading message files

`atm history file MSG PATH [--out FILE]` reads raw bytes from a file named on an agent's `[file] PATH` line.
Use the exact path, or spell out `~/` as the daemon's home. Without `--out`, the bytes go to stdout.
Exit 3 means the message did not name that file; exit 4 means it is outside the sender's folders.

## Sending files

`atm send --attach PATH NAME "text"` attaches a file to a message for a local agent. PNG, JPEG, GIF and WebP
extensions select the picture path (10 MiB each, 20 MiB together); a file without an extension is checked
for a picture signature. `atm send --attach-file PATH NAME "text"` always copies the original as a plain
file, even for large photos or documents named `.png`. Plain files have no size cap, and the message names
where they were saved in the recipient's inbox. Repeat either option to attach more files. After `atm`
reports the send, you can remove the originals. If atmd is too old to handle plain file attachments, the
send fails.

## Sending without waking an agent

`atm send --fyi NAME "text"` queues a message without waking the agent or asking for a reply.
When a message or schedule wakes the agent, waiting FYIs appear in queue order before the waking message,
even if the waking message was sent earlier. If the seat stops first, the sender is told which FYIs were
not delivered. To request an answer or message a person, leave off `--fyi`.
Lone slash commands are separate turns: send them without `--fyi`. Use `--edits` on its own to revise an
undelivered FYI without changing how it is delivered. If a batch cannot fit in a harness's input pipe,
the waking message goes through on its own and the FYIs stay queued.

## Release notes

**Released atmd 0.9.0 and older cannot open a store that holds a message to or from another install.**
Once a message with a remote name is in the log, do not downgrade to those releases. The log of an
install that does not use federation is unchanged.

## Paired installs

With paired installs, use `atm send reviewer@south "text"` and read the conversation with
`atm history reviewer@south`. `--reply-to` and `--blocker` work across the pair. If the peer is down, send
without `--blocker`: the message waits in your store, and the owner's `atm list` shows the queue. A pairing lets the
other install reach your owner address directly (`@owner@south`), even if its reach line names no agents.
Listed people, pictures, files, edits and schedules do not cross installs. The owner's `atm status`
shows unseen peer messages and peer agents waiting for an answer, by their full remote names.
Use `atm history reviewer@south` to read, and `atm seen reviewer@south m17` to mark how far you read.
`atm list` reads each peer's last result without waiting for it: `atmd` waits 15 seconds between attempts,
and shows "no answer yet" until the first result after starting `atmd` or running `atm peer on`.

For Tailscale pairings, use tailnet addresses for `listen` and the peer's `address`. On Linux, check on
both machines that [Tailscale's netfilter mode](https://tailscale.com/docs/reference/netfilter-modes) is `on`
(the default) and its [CGNAT drop rule](https://tailscale.com/docs/reference/cgnat-interoperability) is active.
According to Tailscale's docs and source (not tested live here), that rule drops traffic from assigned
`100.64.0.0/10` addresses that arrives outside the Tailscale interface (`tailscale0` by default). With tailnet
IPv4 on both sides, ATM's exact peer source-address check then admits calls only through Tailscale.
Binding to a tailnet address alone does not enforce this.
If that rule is inactive or you use an IPv6 peer address, enforce Tailscale-interface-only access to the
federation port with a firewall or equivalent policy; the default CGNAT rule does not cover IPv6.
The pair key is the main protection.

Set `login = "name@example.com"` in the peer's `[[federation.peer]]` table on both installs. Without it,
only the address and pair key are checked. After the key opens an incoming request, `atmd` runs
`tailscale whois --json` using its own `PATH` to check that the source IP belongs to an untagged device
of that login in this machine's tailnet map. It does not verify how the connection arrived. A different
login or a tagged device is refused. An address Tailscale does not know counts as a failed lookup, as does
an unreadable or incomplete reply. The delivery stays queued without a notice and normally retries after
15 seconds. This does not check outbound connections.

Only the owner can run `atm peer off south` to stop traffic both ways without removing the pairing.
`off` waits for already-started exchanges before returning. It cannot recall traffic already sent or committed.
The switch survives a restart, and waiting sends end with a notice (on the other install, when it next calls).
`atm peer on south` waits for the old queue to settle before resuming. Final texts and stop notices generated
while off are dropped if the shipper reaches them before the link reopens; those still waiting after it
reopens can cross. A discarded final can also cross after `on` if its checkpoint was lost and the daemon
then restarts.

An agent cannot wait for a reply from a paired install; send plainly or use `--blocker --no-wait`.
Atm delivers a waking message from a paired install in its own turn, not as a slip into a local one.
During that turn, commands identified as coming from the seat cannot manage or restart seats, read other
seats' traces, see full status, change schedules, or send to a third install. A message from the seat's
owner or lead can start a normal turn again. This is not a sandbox: an unboxed process that runs a command
outside its launcher tree can be identified as the owner instead. Reading peer text on purpose, for example
through `atm history` or `atm history --follow`, does not fence a turn; that text is data, like a file read.
If a message-capable harness loses its adapter after switching builds, its surviving runs stay fenced until
restarted with the adapter available. Even a non-managing seat in that state cannot send to a peer.

Renaming or removing a peer does not redirect its queued messages or conversations. A new name is a new
peer: messages still queued for the old name stay in history and their senders are not notified. A retry
from the new name can be stored again, and an answer from it has no link to the owner's old conversation.

Restoring an older message log can reuse message numbers peers have already seen. A peer refuses a reused
number with different content or a missing number below its saved mark. This can last until the restored
store's numbers pass the peer's mark. To start afresh, give the restored install a new name in its settings
and in every peer's settings.

A held message holds up every later message to that peer until it clears. This can happen when a recipient
is starting, the peer returns an internal error, or a large message hits the exchange deadline on a slow
link. The owner's `atm status` shows the hold, and the owner's `atm list` also shows how many messages are waiting.

## Install

The [Quickstart](#quickstart) installer puts the latest x86_64 Linux (glibc) release in `~/.local/bin`;
set `ATM_INSTALL_DIR` to install somewhere else and put that folder on `PATH`.
With Rust 1.99 or newer, use `cargo install atm --locked`, or run `cargo install --path . --locked` from
this checkout to build from source. All three methods install `atm`, `atmd`, and `atm-launcher`.
Install Bubblewrap and tmux for any method; see [Quickstart](#quickstart) step 1.

Default builds include every harness. For a Claude-only build from source, use
`cargo install --path . --locked --no-default-features`. Claude is always included. Use `--features`
to add `pi`, `codex`, `agy`, or `freehand`. Existing seats on an omitted harness still appear in
`atm seat list`, but will not start on that harness. `atm update` builds with the default features;
reinstall from source with your chosen flags to keep a custom build.

`nvim` 0.10 or newer is optional and gives the chat input box Vim keys; older versions (Ubuntu 24.04 ships
0.9) leave the plain box.

`atmd` refuses `atm` run inside an unrecognized Bubblewrap box, such as another daemon's scheduled check.
A terminal or editor installed with Flatpak, Claude Code's own sandbox, or a `bwrap` wrapper of your own is such
a box too: run `atm` from a terminal outside it.

A box in the main checkout can add and remove worktrees it creates during the run. Existing siblings'
Git metadata is read-only, so use a host terminal to remove or prune them. A boxed linked checkout
also needs a host terminal to add worktrees. Sibling worktree changes don't stop a box. Replacing
protected metadata shared by the repository or used by the box's own checkout still stops it.

Linux 6.5 added `SO_PEERPIDFD`, which lets `atmd` identify the exact process that connected. On kernels
without it, `atmd` warns once and takes a weaker hold when it accepts the connection. A PID reused between
connect and that hold can still be mistaken for the original caller. In a time namespace with a nonzero
boot-time offset, this fallback requires Linux 5.11 or newer.

### Run atmd as a user service

On a systemd Linux system, an optional user service keeps `atmd` running after logout and starts it at boot.
Download the script and **preview first** as your normal user:

```sh
curl -fsSLO https://raw.githubusercontent.com/damelLP/agent-tmux-manager/main/scripts/install-service.sh
bash install-service.sh --dry-run
```

The preview shows the unit and the setup commands without changing anything. If `atmd` is running in a
terminal, press Ctrl-C there before switching to the service. Then run:

```sh
bash install-service.sh
atm list
```

If you installed ATM outside `~/.local/bin`, set `ATM_INSTALL_DIR` to its bin folder for both runs (for
example, `ATM_INSTALL_DIR="$HOME/.cargo/bin"` for the default Cargo install). Run both from a shell that can
find your harness on `PATH`. The service adds its folder along with ATM's bin folder and the usual system paths.
If it can't find a newly installed harness later, preview again with `--dry-run --force`; apply with `--force`
and restart with `systemctl --user restart atmd.service`.

If enabling linger fails, an administrator may have to run `sudo loginctl enable-linger "$(id -un)"` so the
service stays up outside login sessions. The script won't replace a different unit unless you pass `--force`.
Review the preview with `--dry-run --force` before doing that. To stop the service and stop it starting at boot,
run `systemctl --user disable --now atmd.service`.

### Ubuntu namespace permission errors

On Ubuntu 24.04, `atm start --seat hello` can fail even with the updated Bubblewrap package. If it says
`hello exited at once`, look in `Last output` or the named output file for:

```text
bwrap: setting up uid map: Permission denied
```

Check for an AppArmor namespace or capability denial for `bwrap` in the kernel log:

```sh
sudo journalctl -k -b --grep='apparmor="DENIED"'
```

**Administrator opt-in.** This profile weakens Ubuntu's user-namespace protection for every local user who
can run `/usr/bin/bwrap`, not just ATM. Stop if you're unsure which policy is installed or loaded, especially
on shared or managed machines. Ask the administrator rather than replacing or adding to an existing policy.

If the log confirms the denial and no AppArmor profile already attaches to `/usr/bin/bwrap`, create
`/etc/apparmor.d/atm-bwrap` as an administrator, using
[Ubuntu's documented per-program profile pattern](https://discourse.ubuntu.com/t/ubuntu-24-04-lts-noble-numbat-release-notes/39890#p-99950-unprivileged-user-namespace-restrictions-15):

```text
abi <abi/4.0>,
include <tunables/global>

/usr/bin/bwrap flags=(unconfined) {
  userns,
}
```

Load the profile, then retry the seat as your normal user:

```sh
sudo apparmor_parser -a /etc/apparmor.d/atm-bwrap
atm start --seat hello
```

This profile fixed the denial in an Ubuntu 24.04.5 VM with AppArmor enabled. The VM used `-r`; `-a` and `-R`
are from the man page, and the add-only load and rollback (`-R`, then `rm`) were not run in the VM.

In an Ubuntu 26.04.1 VM the shipped `/etc/apparmor.d/bwrap-userns-restrict` profile worked without changes.
If a profile already attaches to `/usr/bin/bwrap`, have your administrator check it rather than adding another one.

To undo this local change, including **before switching to a distro profile**, unload only the profile you
added and then remove its file:

```sh
sudo apparmor_parser -R /etc/apparmor.d/atm-bwrap && sudo rm /etc/apparmor.d/atm-bwrap
```

See [Ubuntu's AppArmor guide](https://documentation.ubuntu.com/security/security-features/privilege-restriction/apparmor/#apparmor-unprivileged-user-namespace-restrictions).
Don't turn off AppArmor or ATM sandboxing to get through setup.

## Updating from a checkout

If you [run `atmd` as the `atmd.service` user service](#run-atmd-as-a-user-service) and build it from a
checkout, `atmd` can install one commit of that checkout's `main` and roll back the binaries if the new ones
fail to start. Name the checkout in [`config.toml`](#chat-channels); no restart is needed:

```toml
[update]
repo = "/path/to/the/checkout"
```

Then give the full id of the commit, and optionally who else should hear how it went:

```sh
atm update 0123456789abcdef0123456789abcdef01234567 --notify reviewer
```

Only you can do this: agents and scoped channels are refused, and so is a command that `atmd` started itself,
such as a schedule's `--check` or what a usage probe runs. A channel that acts as you, such as a WhatsApp bridge,
is refused as well unless its table says `update = true`; that is meant for `atm web` alone, see
[the button below](#the-update-button-in-atm-web).

The refusal of what `atmd` started guards against a mistake, such as a check command that runs `atm update`
without meaning to; it is not a boundary. It stops only a command that stays below `atmd`: one that leaves it
(`setsid -f`, `nohup`, a double fork) or that asks systemd to run something is no longer below `atmd`, and is
taken for you. The box is the boundary: an agent in a box can do neither, and with `sandbox = "none"` an agent
acts as you in this as in everything.

The id must be all forty hex digits, and the commit must be `main` or an earlier commit of it; exactly that
commit is built, never whatever `main` has moved on to. `atmd` copies it out of the checkout into `update/` in
its state folder and works only on that copy:

1. `cargo fetch --locked` for ATM and each bridge opted into rebuilding;
2. `cargo fmt --all --check`, `cargo clippy` with warnings as errors, and the whole test suite;
3. `cargo install` into a staging folder, rebuilding ATM with the default features and any opted-in bridges
   offline;
4. the newly built `atmd` checks every saved seat using its settings, skills and MCP grants, sandbox paths,
   and working folder. It checks a start from saved defaults, so the seat needs a `dir` in `seat.toml`.
   The check neither starts nor stops seats, connects to no daemon socket, and leaves the state folder untouched.
   Temporary login usage limits do not block the check. A refusal blocks only for a seat with an agent registry
   record, including one awaiting recovery. Refusals of stopped seats without a record are warnings, even if
   a schedule may start the seat later. Each refusal names the seat and the reason;
5. the installed ATM and bridge binaries are kept under `update/kept/` before the new ones take their place;
6. `systemctl --user restart atmd.service`, and the restarted daemon must say it is that commit.

If a check or the build fails, nothing is replaced. If the restarted daemon does not come up as that commit, the
kept binaries are put back and `atmd` is restarted again. You get one line, `atm 0.9.0 (0123456789ab) live`,
`rolled back` or `not installed`; those you named with `--notify` get the reason and the path of the log, which
is `update/logs/<commit>.log`. To have the same people told of every update that names nobody itself, list them
in the settings: `notify = ["reviewer"]` in the `[update]` table.

The steps before the new binaries take their place have two hours in all. A step still running then is killed
with everything it started, and the result is `not installed` with `timed out` as the reason. Each restart has
two minutes.

If the updater itself is killed after the new binaries took their place (the machine goes down, or systemd ends
it at its limit of three hours), the new binaries stay where they are, live or not. The next `atmd` that starts
tells you `update interrupted`, and those you named are told that the binaries that were live before are under
`update/kept/`, in its newest folder; copy them back over the installed ones and restart `atmd` to return to
them. If you also rebuild bridges, `channels/destinations.json` in that folder maps each bridge command to
its previous binary (`null` means the command did not exist; remove the newly installed file). The five
newest of these folders are kept.

The checks and the build are not boxed. The commit's build scripts and tests run as you: they can read whatever
you can read, your whole home included, and can open the network themselves. Update only to a commit you would
build and test by hand.

The updater only sets their environment. It passes on nothing else of its own, so no key or token reaches them
that way:

- `cargo` itself is offline except during `cargo fetch --locked`, which downloads dependencies named in the
  lockfiles, as a build by hand does.
- `HOME` is a folder of the updater's own, emptied before each update. tmux's socket folder and the runtime
  folder are its own too, so a test that starts tmux without naming a socket does not reach your tmux server.
- Cargo's and rustup's folders are your real ones (`CARGO_HOME` and `RUSTUP_HOME` if systemd's user environment
  sets them, else `~/.cargo` and `~/.rustup`), and the temporary folder is `/tmp`.

Agents can write the checkout, so `git` is never run inside it: `main` is fetched from it into a repository
of `atmd`'s own, and read there. The fetch still runs git's serving side on the checkout, with settings of its
own in place of the checkout's, and every `git` started for an update may use 4 GiB of memory and write files
of 2 GiB at most: a checkout made to be heavy fails to be fetched instead of filling the machine.

`git`, `cargo` and `systemctl` are found on the `PATH` that `atmd` runs with. A state folder under `/tmp` or
`/var/tmp` (a custom `ATM_CORE_HOME`) cannot update: the build happens inside it, and the test suite's boxes
refuse folders there.

`atm version` prints what `atm` and the running `atmd` were built from. A build that `atm update` made names its
commit, `atm 0.9.0 (<commit>)`; to get the same from a build of your own, set `ATM_BUILD_COMMIT` to the full
commit id when you run `cargo install`.

### Rebuilding a channel bridge

Add `build` to the bridge's `[[channel]]` table to include it in future updates. For example:

```toml
[[channel]]
name = "whatsapp"
command = "/absolute/path/to/private/bin/atm-wa"
build = "crates/channels/atm-wa"
```

The directory must be below `crates/channels/` in the same fetched commit, with no `..` or links out of the
checkout. It needs its own `Cargo.lock` and must install exactly one executable. The updater fetches that lockfile's
dependencies and builds the bridge offline. It replaces the absolute `command` path before restarting `atmd`
and rolls it back along with ATM if the update fails. Keep the command outside ATM state and where no seat can
write it or its parent folders; a managed command cannot be a symlink or pass through one. Channels without
`build` are left alone. The outcome lists which channels were rebuilt and which were not. `build` does not give
a channel permission to request an update.

### The update button in `atm web`

To give the OK from a browser or the phone, mark the [web channel](#web-chat-on-desktop-and-phone) in
`config.toml`, then run `atm channel start web` again, which restarts it with the new settings:

```toml
[[channel]]
name = "web"
command = "/absolute/path/to/atm"
args = ["web"]
update = true
```

`update = true` lets that channel ask for an update as you. Leave it out of every other channel; one with a
`people` line cannot have it.

The page then shows the running version under **atm**, above the agents. Tap it: `atmd` fetches `main` of the
checkout itself and the sheet shows what is live, the full id and the subject of the head of `main`, and how many
commits it is after what is live. Both are read from the commit itself, never from a message an agent sent; the
subject is still only what the commit's author wrote, and the id is what names the code. **Install** and then
**Yes, install** send back exactly the id that was shown. If `main` has moved since, or that commit is already
live, nothing is installed and the page says so; look again and decide again. Only the head of `main` can be
installed here; an earlier commit stays a job for `atm update`.

After the tap the sheet follows the update: the step it is at, then the result and the reason if it did not go
live. The page keeps following the update even if you close the sheet. The last result line appears above
chat until you dismiss it with ×. That browser remembers dismissal for that update attempt across reloads.
`atm chat` shows new results in the conversation footer, not the previous result when you open it.
`atmd` and `atm web` restart during an update, so the page cannot ask for a moment; it keeps asking. If the
reply to the install request is lost, the page checks update status without sending the request again. If the
updater's unit could not be started, the page says why. If it was started and its updater has not shown itself
after a minute and a half, the update counts as interrupted, and the reason names
`journalctl --user -u atm-update`, where the unit's own words are. While an update is on its way or at work,
`main` is not looked at: the sheet shows the update, and a second one is refused.

As with Trace, the button needs a paired browser with the configured owner login, and the page of another site
cannot press it.

## Running agents without a sandbox

Agents use Bubblewrap by default. A missing or broken `bwrap` fails the start; it never disables isolation.

For grants, custom logins, and harness packages, ATM checks symlink targets in the first two levels of small credential folders like `~/.ssh` (up to 512 entries per folder); deeper links are not checked.

ATM refuses to mount known login folders as harness packages. A non-default login set only in an interactive
shell is not visible to an already-running daemon. Use an absolute path (or `~/…`) in a seat login setting,
or set the harness's home variable in the environment that starts `atmd`.

When a launch path comes from a writable grant, ATM checks the writable grants for that run, not grants
held by other seats. Don't grant a seat write access to a harness installation used by other seats or by
the host: that access lets the seat replace code those other runs rely on.

To run agents directly as your login on a trusted machine, put this in the daemon's `~/.config/atm-core/config.toml`
(or `$ATM_CORE_HOME/config.toml` when using a custom state directory), then restart `atmd`:

```toml
[sandbox]
provider = "none" # default: "bwrap"
```

**There is no file or network isolation with `none`.** Agents inherit `atmd`'s environment, act as you, and can
read and write anything you can, including credentials and ATM's state. Read-only/read-write grants, Git locks,
and offline settings do not apply. Harnesses still use their usual ATM headless flags, including flags that
bypass tool permission prompts. Start `atmd` from the environment you want the harnesses to inherit.

If an unboxed agent runs `atm` through a tmux server you started, the daemon treats the command as yours.
Its checks for agent callers do not apply: the command can pair browsers and manage seats as you.

Agents use your normal harness setup: ATM does not select or roll over logins or inject seat skills or MCPs.
Seat souls and notes paths still work where supported. This setting applies to new runs: if you switch to
`none`, a boxed agent comes back unboxed the next time it starts or restarts. Stop existing agents before
switching providers.

A boxed scheduled `--check` acts as a limited caller of its seat, even if the seat is stopped: it can use
`atm me` and `atm list` (local entries only), plus `atm usage` if the seat has `manage` enabled. The daemon refuses
all other requests from the check, including `atm status`, `atm peer list`, and `atm send`.

No harness login is mounted in the check. To run `atm` in the box, the socket path must fit Linux's Unix socket
pathname limit at the state folder's real path, not just through a shorter host alias.

With `sandbox.provider = "none"`, scheduled `--check` commands run unboxed too and need no `bwrap`:

- A check runs as you, with `atmd`'s environment and none of its seat's grants. An `atm` command in it acts as
  you, not as the seat.
- Nothing cleans up after a check: a background child it leaves behind keeps running once the check exits. A
  timeout kills the check's process group only, so a child that left the group (with `setsid`, for example)
  outlives that too.
- A background job that keeps the check's output open holds the check until its 60-second timeout, which wakes
  the seat. Redirect background jobs (`>/dev/null 2>&1`).

Bubblewrap boxes share the host's network unless the agent is offline. Every agent that is not offline can
reach services on the host's `127.0.0.1`: do not rely on loopback alone to restrict access. Require the
service's own authentication if agents should not have access.

With Bubblewrap, ATM masks the state folder's real path, even if `ATM_CORE_HOME` points to it through a symlink.
As with the home folder, another route to the same data (such as a bind mount or a btrfs/ZFS snapshot) can still be
visible through the read-only host root.

When a process outside a running box atomically replaces a read-only locked file or seat mask inside a host-mounted
login or repository folder by rename (for example Claude saving `settings.json`, Freehand saving `config.json`, Agy
replacing `~/.gemini/config/mcp_config.json`, or host `git config --local` rewriting `.git/config`), Linux detaches
the box's bind mount on that file. To cover this:

- `atm-launcher` watches the parent directories of every lock, mask, and overlay under a host bind (writable or
  read-only) with `inotify`, re-verifies every lock's inode before releasing `bwrap`, and immediately `SIGKILL`s the
  box on any detach.
- If the `inotify` queue overflows (for example from a sibling box renaming its own temp files), `atm-launcher` opens
  `/proc/<child_pid>` once as a directory descriptor and checks only the real protected lock mount points in
  `mountinfo`, killing the box only if a lock mount is actually gone or `mountinfo` cannot be verified. Non-mount
  intermediate directories such as `<repo>/.git` or `~/.claude/bin` are not required to appear in `mountinfo` (moving
  them moves their leaf mounts, which is caught). On distributions where `bwrap` is installed setuid-root, a
  non-dumpable box init process may deny `/proc/<child_pid>/ns/mnt` reads, in which case overflows fail closed.
- `atm-launcher` pre-creates two marker files (`lock-watch.running` and `lock-watch.killed`) in the agent's masked
  state folder at start. A normal exit unlinks both (`unlink` needs no free disk space); a lock kill writes and
  `fsync`s `lock-kill.json` best-effort, `fsync`s `lock-watch.killed`, unlinks only `lock-watch.running`, and `fsync`s
  the agent folder before sweeping children, leaving `lock-watch.killed` behind so `atmd` refuses auto-restart and
  logs/delivers a lock-kill notice even if disk space or quota blocks `lock-kill.json` and across `atmd` restarts.
  When the history log cannot be appended (for example on a full disk), the notice falls back to `atmd`'s stderr log
  rather than a persistent owner message; an `atmd` crash after unlinking `record.json` and before writing the notice
  is also not recovered on restart (the seat stays stopped rather than auto-restarting). A crash (`SIGKILL`) or power
  cut leaves both markers intact so boot recovery keeps restarting seats (a power cut within seconds of a lock kill,
  before the report and marker unlink reach durable storage, may still be treated as a crash on reboot). If cleanup
  keeps failing after a lock kill, the seat stays listed and dead until the next `atmd` reload, and is not restarted.
- Running `git config`, `git push -u`, `gh pr checkout`, or Claude `/model` outside a box rewrites locked files by
  rename and will stop running boxes that share that repository or login.
- **Known shared-folder cost:** a box with write access to a shared repository or login folder can deliberately stop
  every box sharing that folder — for example by running `mv .git .gx; mv .gx .git`, or a plain Pi box renaming
  personal files that a Pi seat masks on the same login folder. Moving a watched directory trips `inotify` directly
  (`IN_MOVED_FROM` / `IN_MOVE_SELF`) and kills every box watching that folder, including the box that did it; the
  `mountinfo` overflow check does not prevent deliberate folder moves.
- Each boxed agent uses one `inotify` instance (and one watch per unique locked parent folder); if the kernel's
  per-user `fs.inotify.max_user_instances` or `fs.inotify.max_user_watches` limit is exhausted, boxed starts fail
  closed rather than running unwatched.
- **Residual race:** `inotify` is asynchronous, so a brief scheduling window (typically microseconds, longer under
  heavy load) remains between the host rename and `SIGKILL` landing in which a box racing that path could write to
  the replacement file. Always inspect the file named in the notice before running your harness or `git` unboxed, and
  avoid editing shared login settings or `.git/config` while untrusted boxes run against them.

## Agent profiles in chat

The profile sits at the bottom of the agents column, in up to 20 rows, and follows the selected agent. It
shows its model, skills, MCP servers, working folder and configured access. Press `p` in chat's normal mode
to hide or show it. In the profile, `j` and `k` scroll; the mouse wheel works with tmux's `mouse on`.

Press `e` in Agents or Profile to edit the selected agent's `seat.toml` in a tmux popup. It opens a copy in
`$VISUAL`, `$EDITOR`, `nvim`, or `vi`, in that order. If a save is rejected or the file changed meanwhile, the
editor reopens with a comment explaining why. Fix and save, or quit unchanged to cancel. Saved settings are
read the next time the agent starts; this does not restart it. In Talk, `e` still edits your message.
Try this on fictional seats with `scripts/chat-demo.sh`.

## Restarting a seat

`atmd` is reserved for daemon notices. You can't create a seat or start a throwaway agent with that name.
An existing `atmd` seat can still start and keeps its history, but `atm seat new` can't recreate it after removal.

From a seat, run `atm restart` to start fresh after your current turn and its reply. The owner or a managing
seat above yours in the lead tree can use `atm restart NAME`. An idle seat restarts without waiting for a turn.
The new run reads `seat.toml` again and receives a message to read its handover. The command acknowledges the
request, not its completion; if the new run cannot start, the seat stays stopped and atmd notifies the requester.
If either harness cannot be messaged (currently Codex), restart refuses without stopping the old run; use
`atm stop` and `atm start --seat` instead.

When atmd starts, it brings back seats that were running before it went down; stopped seats stay stopped.

## A seat's voice

Set `voice` in the seat's `seat.toml` with `atm seat new NAME --voice VOICE` or `atm seat update NAME --voice VOICE`.
A person or a managing agent above the seat in the lead tree can set it; a seat cannot change its own voice.
Channels such as `atm-wa` use it for spoken replies, falling back to `voice` in `[speak]`, then to `default`.
Use `atm seat update NAME --no-voice` to clear it. Voice changes don't require a restart.
`atm seat show NAME --json` prints one JSON object on one line, with a `voice` field only when set.

## Freehand agents

`--harness freehand` runs an agent on Microsoft's Freehand through `freehand acp`. Install Freehand with its own
installer and log in:

```sh
freehand login
```

atm sets no API key. A boxed agent uses your own `~/.freehand`, as a Claude agent uses `~/.claude`. Without a
sandbox (`provider = "none"`) an agent uses your Freehand setup as it is.

A Freehand agent started without `--model` runs on `gpt-6.2-astra`, not on the model your Freehand settings name.

This is a first step, with limits:

- A message sent while the agent is working waits for the turn to end. `atm interrupt` still stops the turn.
- A seat's skills are not passed on, and a seat with MCPs does not start.
- The trace shows no steps, and `atm usage` and the context count show nothing for Freehand.
- A seat's soul opens its first message, since Freehand has no option for it.
- In a box, `config.json`, `AGENTS.md`, `skills`, `commands` and `hooks` in `~/.freehand` are read-only, with what
  your hooks, MCP servers and project scripts name in that folder. atm creates the five empty in `~/.freehand` if
  they are missing.
- A box shows `AGENTS.md`, `skills` and `commands` empty, whatever yours hold, so an agent runs without your own
  instructions, skills and commands. (An agent without a seat whose definition file sets `personal = true` under
  `[sandbox]` sees yours.) `config.json` is shown as it is, so an agent still has your MCP servers and hooks.

The rest of `~/.freehand` stays writable in a box, because Freehand itself writes there. An agent that turns
against you can read your sessions and other agents', and can use that folder to make your own Freehand, run
outside atm, run a command or overwrite a file:

- Sessions, and sessions in the trash: one it wrote can change the commands' environment and what the model is told
  when you resume or restore it.
- Undo snapshots, and the work trees and workspaces the workbench keeps there: git settings it wrote can run a
  command the next time Freehand asks git about that folder. A work tree's `AGENTS.md`, skills and commands are
  trusted as the project's are.
- The sockets of your running MCP servers, and the address and token of a running `freehand web`.
- `copilot-sdk`, the folder Freehand gives the Copilot runtime.
- A folder in `~/.freehand` that an MCP server's `env` names in a search list (`PATH`, `NODE_PATH`, `PYTHONPATH`,
  `LD_LIBRARY_PATH`) and that is not there yet: an agent can make it, and the server then runs or loads from it.
- A bug in Freehand 0.1.5: it writes your sign-in through a temporary file in that folder and follows a link put
  at that name, so a link an agent plants there makes your own Freehand overwrite the file the link names, anywhere
  you can write (`~/.bashrc`, say), at its next token refresh.
- If Freehand outside the box atomically replaces a locked file (`config.json`, when you change a setting),
  `atm-launcher` immediately `SIGKILL`s the running box and `atmd` sends you a notice naming the box and file. A
  brief (typically microsecond) race window remains between the rename and `SIGKILL`, so check that file before
  running Freehand unboxed.

Until these are closed, give a Freehand agent only work you would trust with your own account.

## Subscription usage

`atm usage` shows subscription windows for the default Claude and Codex logins and any others configured on a seat.
An OpenAI row covers pi too if it uses the same ChatGPT account. If `agy` is installed, Gemini rows show both
quota groups for its default login (`~/.gemini/antigravity-cli`).
Reset times are local; `*` marks the binding window when it can be identified. `atm usage --json` prints one object
per row, with reset times in Unix seconds. People and agents with `manage` may request usage. The daemon caches
each login's answer for a minute and asks the harness itself for usage, without opening credential files or
starting a model turn.

## Messaging health

`atm health` shows today's counts and the previous six dates, using the owner's configured time zone (UTC by
default). Only the owner and running seats with `manage` can read the report. It shows totals, not identities or
message contents:

- **Double answers:** person-authored messages that got a second answer, counted on the day of that answer.
- **Held deliveries:** spells in which a seat had a wake waiting and did not take any input for 15 minutes. The
  seat's lead (or the owner if it has no lead) gets one notice per spell.
- **Unnoticed stops:** unexpected seat exits known to atmd for which it stored no notice to the lead (or to the
  owner for a seat without a lead). This does not count deliberate stops and restarts or infer crashes from silence.

## Chat channels

To have `atmd` keep a bridge running, edit `~/.config/atm-core/config.toml` (or
`$XDG_CONFIG_HOME/atm-core/config.toml` if `XDG_CONFIG_HOME` is absolute). If `ATM_CORE_HOME` is set and
nonempty, use `$ATM_CORE_HOME/config.toml` instead:

```toml
[[channel]]
name = "relay"
command = "/absolute/path/to/bridge"
args = ["run"]
```

The old `~/.local/state/atm-core/config.toml` still works for now if the new file is missing. `atmd` asks you
to move it at startup. The daemon also reads the legacy `channels.toml` in the state directory
(`$ATM_CORE_HOME` or `~/.local/state/atm-core`). Both `config.toml` and `channels.toml` are optional, but a
channel name can appear only once across them. The daemon ignores other top-level settings in `config.toml`
when reading channels.

Use an absolute executable path and list arguments separately. The bridge runs in the foreground as the
owner, from the owner's home directory unless boxed (see below). For unboxed bridges, `atmd` removes inherited
`ATM_*` variables, then sets `ATM_CORE_HOME`
only if the daemon itself uses an override. The bridge's `atm` commands go to that daemon and act as the owner.

To hold a bridge to certain people instead, add a `people` line with listed people (`atm person add`):

```toml
[[channel]]
name = "relay"
command = "/absolute/path/to/bridge"
people = ["ada"]
```

Such a bridge can only send as those people (`atm send --as @ada`), read their conversations and run
`atm me`; `atmd` refuses it everything else. The owner's own name cannot be on the line. This stops a bridge's
mistakes and text that steers it, not hostile code: by default the bridge still runs as your login, outside any box.
[How to write a channel](crates/channels/README.md) has the details.

Set `scope = "speaks-for-owner"` in a `[[channel]]` table to let the bridge relay plain messages from you to
local agents without managing ATM. An optional `people` list also allows it to relay for those listed guests,
subject to their reach. Either kind of relay may use `atm send --attach` or `atm send --attach-file`. It can read and follow your
conversations and theirs, use `atm history file` for files named there, run `atm me`, and read a seat's
voice with `atm seat show`. Relayed messages keep their human sender and record the channel in
`via_channel`. Everything else is refused; this scope cannot use `update = true`. Like `people` alone, it
restricts ATM requests, not what code running unboxed as your login can do.

```toml
[[channel]]
name = "phone"
command = "/absolute/path/to/bridge"
scope = "speaks-for-owner"
people = ["ada"]
```

Names on a `people` line are bare, without the `@` that `atm send --as` takes.

### Box a bridge

Opt in with `box = true` and `folder` in the bridge's `[[channel]]` table. A boxed bridge must have a
`scope = "speaks-for-owner"` or a `people` line; a bridge with full owner authority cannot be boxed.

```toml
[[channel]]
name = "whatsapp"
command = "/absolute/path/to/bin/atm-wa"
args = ["run", "--config", "config.toml"]
scope = "speaks-for-owner"
box = true
folder = "/absolute/path/to/whatsapp"
```

Create `folder` before starting the bridge. Use its canonical absolute path, not a symlink, the owner's
home, ATM state, or a sensitive directory such as `~/.ssh`. If its folder is unavailable, only that bridge
cannot start. The folder is the bridge's working directory and `HOME`, and the only host
folder it can write to. It sees system programs and libraries, its own executable, the `atm` executable
on the daemon's `PATH`, and ATM's `config.toml` read-only. Keep executables outside `folder`. The daemon
socket is available; the bridge keeps its channel identity and request scope. `send --attach` and
`--attach-file` can only attach regular files inside `folder`, without symlinks. The network is shared
with the host, including access to localhost services; the box does not filter it.

For `atm-wa`, put its own config and `state_dir` inside `folder`, and use `atm = "atm"` in its config.
If you use `account_dir`, set it to a directory inside `folder`, such as `<folder>/account`. Stop the
supervised bridge before running `atm-wa pair` by hand, unboxed, with the same config.

### Building a connector

A bridge to another service is a small program in any language. It needs two commands: `atm history --follow
--json` to read what agents say to a person, and `atm send --as @NAME` to bring that person's messages in.
Their formats are a versioned contract that outside programs can rely on.
[How to write a channel](crates/channels/README.md) holds the contract, the rules for the `people` line, and a
complete example in about 100 lines of Python ([echo.py](crates/channels/echo/echo.py)) to start from.

- `atm channel list` shows the channels and their state. `atm list` still shows agents only.
- `atm channel show relay` shows the command, whom it acts as (`acts as: the owner` or its people), the log
  path, and recent output.
- `atm channel stop relay` stops it until a manual start or the next daemon restart. Stop it before pairing
  it by hand.
- `atm channel start relay` reads that channel's settings again and starts it. A running channel with changed
  settings is restarted; an unchanged one is left alone.

Each bridge starts in its own session. Stopping it sends TERM to the bridge and its children, then kills
any still running after 10 seconds. On exit the remaining children are cleaned up and the bridge restarts
after 1 second, with repeated failures backing off to 5 minutes. After a daemon crash, the next daemon
stops the recorded bridge tree before starting another.

Output goes to `channels/relay.log` in the state directory; each start keeps only the last 1 MiB of the old log.

## Web chat on desktop and phone

`atm web` shows your agents and conversations in a browser. You can reply, copy messages, send pictures,
open them full-screen, and stop an agent after confirming. Use `+` to select several pictures at once or add
more later. Remove any picture from its chip before sending. A message can have up to 32 pictures, at most
10 MB each and 20 MB together. If the daemon disconnects, the page keeps the draft and pictures; press Send
again yourself when it reconnects.

Spend two seconds at the end of a conversation to clear its unread count; the **new** line still marks where the unread messages began.
Tap the usage meter above the agents to see each login's subscription limits and reset times, or read them again with **Refresh**.

**Pictures** in Details collects the pictures from the messages you have loaded. Scroll back in Talk to
load older messages and their pictures. Open any thumbnail to swipe or step through the pictures. Use
**Talk / Details** on a narrow screen; a wide window has a third column with a button to give Details more
room. On a keyboard, `3` opens Pictures, `t` shows or hides Details on a wide screen (opens it on a narrow
screen), and `w` changes how much room it has on a wide screen.

**Trace** (`1` on a keyboard) shows the last three turns and follows the agent as it works. Use **Earlier
turns** to read back, and open a tool result to read its body. Only a paired session with the configured
owner login can read Trace; the daemon applies the same rules as for the terminal trace pane.

When an agent names a file on its own `[file] /absolute/path` line, tap its name in Talk. Named pictures
join **Pictures**; other files appear under **Artifacts** (`4`), newest first among the loaded messages.
Markdown files open as formatted documents in Details; use **Source** to open the original text.
Preview HTML or plain text in Details or open it in a tab; other files have a Download link. Previews do
not run scripts or load remote resources. As with Trace, reading a file requires a paired session with
the configured owner login, and the daemon checks that the file is in the sending agent's folders.

To try it without your real agents, run `scripts/web-demo.sh` in a checkout with `ATM_WEB_DEMO_PUBLIC_URL`
set to your Serve HTTPS origin and `ATM_WEB_DEMO_LOGIN` to your exact Tailscale login. Point Serve at the
printed loopback backend, then open the HTTPS address and enter the code. Set `ATM_WEB_DEMO_PORT` if you need
to know the loopback port in advance (default `0` lets the system choose a free port). Enter in the demo's
terminal prints a fresh code; Ctrl-C stops both private processes. The demo does not start or change Serve itself.

For development without a tailnet, `node scripts/web-demo-https.mjs` (with OpenSSL installed) runs that
private stand-in demo at `https://atm-web-demo.localhost` on a free port. Accept its throwaway certificate
in a test browser profile. This helper is only for the stand-in; never use it to proxy your real ATM.

For your own agents, add a channel and a `[web]` table to the same [`config.toml`](#chat-channels):

```toml
[[channel]]
name = "web"
command = "/absolute/path/to/atm"
args = ["web"]

[web]
port = 8787
public_url = "https://desk.example.ts.net"
login = "you@example.com"
```

Use your machine's Tailscale HTTPS origin (no path) and your exact Tailscale login. `atm web` listens only on
`127.0.0.1`, never on a network interface. Run `atm channel start web`, then on that machine run:

```sh
tailscale serve --bg http://127.0.0.1:8787
```

Use the HTTPS address printed by `tailscale serve`. It must match `public_url`, and Serve must pass the login
header. Use Serve on your tailnet, not Tailscale Funnel. **Serve only `atm web` on that tailnet name.** The
browser sends the pairing cookie to the same name even on another port or path. Neither `localhost` nor a
loopback IP address can be the pairing origin; use the configured HTTPS address in the browser.

`atm web`, `atm web pair`, and `atm web unpair` require a running `atmd` to verify that the caller is not an agent.
Run `atm web pair` in your own terminal on the machine and enter its eight-digit code on the page. The code is
single-use, lasts five minutes, and is cancelled after five wrong tries. Pair each browser or installed app
separately. A pairing expires after 90 days; open the page and pair again. Run `atm web unpair` to forget every
device early. Pairing state lives in `$XDG_STATE_HOME/atm-web/` (default `~/.local/state/atm-web/`). Its resolved
location must be inside your home directory, but outside ATM's state and agent mounts. If you set
`XDG_STATE_HOME`, use the same value for `atmd` and your pairing shell.

### Phone notifications

While `atm web` is running, it can notify your phone of new messages that are still unread after a few
seconds, even when the page is closed. Tap a notification to open that agent's conversation.

- **iPhone or iPad:** At the HTTPS address, tap **Share → Add to Home Screen**. Open `atm` from the home
  screen and pair it there.
- **Android:** Open and pair the HTTPS page in a browser that supports push. You can also use the browser's
  install or add-to-home-screen option to open `atm` as an app.

On each device, tap the bell above the agents, tap **Turn on**, and allow notifications when asked.

Your phone's push service (such as Apple or Google) receives the subscription address, the time and size
of each push, and a signed token with a contact address. The body is encrypted for your phone and contains
only the agent's name, never the message text. There is no separate account to set up. Set `push_contact`
under `[web]` to a `mailto:` or `https:` contact if needed; the default is `mailto:atm@example.com`.
A push service may refuse a contact it does not accept. `atm web unpair` removes every subscription.
After pairing again (after `atm web unpair` or the 90-day expiry), tap **Turn on** in the bell sheet to
restore notifications.

## People's time zones

The owner can list people with `atm person list` and assign assistants:

```sh
atm person add ada --reach helper --assistant helper
atm person assistant "$(id -un)" helper
```

An assistant is named by seat, or by agent ID if it runs without a seat. For an agent, `atm person list`
shows only the names, assistants and time zones of the people it assists, without their reach lists.
The owner and each person's named assistant can run `atm person tz ada Asia/Kolkata` (or
`atm person tz ada --clear`). Use the owner's login instead of `ada` to set the owner's zone.
Message headers show the sender's time beside machine time when those zones have different offsets.
The owner can revoke the assignment with `atm person assistant ada --clear`.

## Dictating a message

In the talk pane's `NORMAL` mode, including Vim normal mode in the box, hold Space to record and release it to
finish. For a longer recording, tap Space to start and tap it again after a second to finish. Enter also finishes
recording; Esc discards the recording or cancels transcription. While writing, Space still types a space.

While you talk, chat sends the recording so far to your server about every two seconds, then the whole of it
once more when you finish. The words are appended to your draft, without sending. With Vim, you stay in Vim normal mode
at the end of the text: Space adds more dictation, `i` or `a` lets you edit, and Enter sends. Without Vim, the
draft stays visible in talk normal mode; press `i` to open the plain box.

Install `curl` and one of `pw-record`, `parecord` or `arecord`. Add a `[transcribe]` table to
[`~/.config/atm-core/config.toml`](#chat-channels), using the same XDG, `ATM_CORE_HOME`, and fallback rules
as for channels:

```toml
[transcribe]
url = "http://localhost:8000"
language = "en"
model = "large-v3"
```

`url` is the required HTTP(S) base address of your own server, without credentials, a query or a fragment.
Chat appends `/v1/audio/transcriptions` and uploads the WAV as a multipart `file`; the server must return
plain text when requested. `language` and `model` are optional values for that server. Chat reads the
settings at the start of each dictation.

Recording uses the microphone on the machine running `atm chat`, not the microphone on the other end of an
SSH connection.

## Panes of your own

Any program named `atm-chat-NAME` on your `PATH` is a pane you can add to `atm chat`. Press `w` in any part,
pick a name and press Enter: the program opens below the trace pane and the keyboard moves into it.
If that named pane is already open in this window, `w` moves the keyboard there without opening another.
`atm chat NAME` runs the same program in the pane you are in. The names of chat's own parts (`agents`, `talk`,
`trace`, `profile`, `focus`) cannot be used.

The program is an ordinary one. To follow the agent selected in the window it can read
`atm chat focus --follow --json`, which prints that agent's status, with its folder, each time another agent
is selected. The demo's `diff` pane, [`scripts/atm-chat-diff`](scripts/atm-chat-diff), shows the selected
agent's uncommitted changes that way; `scripts/chat-demo.sh` puts it on the demo's `PATH`.

To have panes open with the chat, name them under `[chat]` in
[`~/.config/atm-core/config.toml`](#chat-channels), the file `[transcribe]` is in:

```toml
[chat]
panes = ["diff"]
```

`panes` is a list of names, never of commands: `"diff"` stands for `atm-chat-diff` on your `PATH`, and a name
has only letters, digits, `-` and `_`. When `atm chat` lays out its window, the named panes open below the trace
pane, one under the other in the order named, and the keyboard stays where it is. Each one takes the lower half
of the pane above it: the first takes half of the trace pane's height, the second half of the first's, and so
on. With two names the trace pane keeps half its height and each named pane has a quarter. `=`, which puts the
default layout back, also opens a named pane that is not open, in its place: below the nearest pane named before
it that is open, or below the trace pane when there is none, and it takes half of that pane's height. If a name
has no program on your `PATH`, or the setting cannot be read, the chat starts without that pane and the footer
says why. Chat reads the setting each time it lays out the window. `panes` is the only key read under `[chat]`:
any other key there is ignored, so a misspelt one (`pane = ["diff"]`) opens nothing and says nothing.

## tmux settings for `atm chat`

`atm chat` never changes your tmux configuration. A few things it offers work through tmux, and each takes at
most one line in your `tmux.conf`. All are optional. Put a line at the end of the file, then load it with
`tmux source-file ~/.tmux.conf` or restart tmux.

### Ctrl-click opens a web link

A web address or a markdown link in a message is drawn blue and underlined, and the chat tells the terminal where
it goes. With `mouse on`, tmux takes the click, so it is tmux that opens the link:

```tmux
bind -n C-MouseDown1Pane if -F '#{m/r:^https?://,#{mouse_hyperlink}}' 'run-shell -b "xdg-open #{q:mouse_hyperlink} >/dev/null 2>&1 || true"' 'send-keys -M'
```

- It opens `http` and `https` links only, from any program in any pane. Every other Ctrl-click goes to the
  program in the pane, as before.
- `#{q:...}` quotes the address for the shell. Keep it: with quotes of your own in its place, a link could run
  commands.
- The ending, `>/dev/null 2>&1 || true`, keeps the pane as it is when the opener prints something or fails.
  Without it tmux shows that output over the pane.
- `xdg-open` is the opener on Linux. Elsewhere, put your system's opener in its place.
- Without the line, links are drawn the same and do not open. It needs a tmux that knows hyperlinks (3.4 or
  later; tried on 3.8).

### Prefix `a` jumps to the agents pane

```tmux
bind a if -F '#{S:#{W:#{P:#{?#{==:#{@atm-part},agents},1,}}}}' { run-shell -C "switch-client -t '#{s/ .*//:#{P:#{?#{==:#{@atm-part},agents},#{pane_id} ,}}#{W:#{P:#{?#{==:#{@atm-part},agents},#{pane_id} ,}}}#{S:#{W:#{P:#{?#{==:#{@atm-part},agents},#{pane_id} ,}}}}}'" } { display-message 'no atm chat is open' }
```

It goes to the agents pane of the chat in this window if there is one, else of one in this session, else of any.
With no chat open it says so. Put it after anything else that binds prefix `a`.

### Click, drag and scroll in the conversation

Click a message to pick it for `r` (reply), `y` (copy) or `e` (edit when available). If you were writing,
the click leaves your draft intact. Click the draft box to start writing; this doesn't move the cursor in a
box you're already using. These clicks don't act in prompts, overlays or during dictation.

Drag over text to copy it: the words alone, with wrapped lines joined again and without the bars, padding or
frame. `y` copies the picked message as it was written. The wheel scrolls. In tmux, clicking, dragging and
scrolling need `mouse on`; they need no bindings of their own.

- The copy goes to tmux's buffer, and tmux passes it to the terminal you are attached from, whatever
  `set-clipboard` is. So it reaches the clipboard of the machine you sit at, over ssh too. Your terminal must
  accept a clipboard set by a program (OSC 52); most do unless it is switched off. Where the chat's machine has
  a display, `wl-copy` or `xclip` gets the text as well.
- With tmux inside tmux, for example a local tmux with ssh in one pane, the outer tmux drops the copy unless it
  has this line:

  ```tmux
  set -g set-clipboard on
  ```

- Shift and drag is still your terminal's own selection.

### Click to select an agent

In the agents list, click any row of an agent to select it and start writing to it in the talk pane. The wheel
moves the selection one agent at a time. These also need `mouse on` in tmux. Outside tmux, a click just selects
the agent.
