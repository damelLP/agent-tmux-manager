# Federation U3: paired text mail

Linux builds with `peer-directory` and an explicit, pinned peer configuration
can exchange text notes. Upgrade **both machines together**. The v2 Hello is
incompatible with v1; while one machine is on v1 the link is offline and
queued notes wait. Send and Receipt frames are unchanged: each mail turn,
including an empty one, ends with the v2 Seats frame. The journal checks its
permanently bound peer's host and incarnation before either mail turn (see
[paired seat directories](peer-directory.md)).

**Do not downgrade a paired journal in place.** Older daemons cannot enforce
the permanent binding or rebuild saved v2 seat lists. A pre-U3 daemon
can skip the `msg.peer_received` fact and then reject later delivery or read
facts referring to that missing inbox row. Upgrading both sides together does
not make a later binary downgrade safe. Before pointing an older daemon at
that state, require a separately reviewed recovery plan.

From a live named pane:

```
atm peer send beta:project/name --body 'note'
atm inbox --id m42
atm peer reply m42 --body 'answer'
```

`peer.send {host,to,body}` and `peer.reply {id,body}` return `{id}` after
syncing the local outbox, including while the link is down. This numeric ID
is not the recipient's local inbox ID. The sender is derived from the Unix
socket's kernel credentials, live Linux peer pidfd, the daemon's own tmux
server, and the organisation binding. For reply, that same actor lookup must
find the exact committed peer-note inbox row addressed to the bound seat.
The route comes from its saved origin, not a caller-supplied sender, target,
declared pane, post ID or a separate `msg.inbox` request. This does not isolate
mutually hostile processes sharing an OS account and tmux server.

For a full remote inbox row, `content.from` is `host:project/name` and
`origin` is `{host,from,id}`, where `id` is the sender's outbox ID. Local
inbox rows and generic write-side `Address` are unchanged. A managed
metadata-only read keeps its body redaction and omits the sender's outbox ID.
Chat can read a qualified author but does not turn it into a local compose
address. Remote notes are not local channel posts or system start lines.

## Commit and retry

On authenticated Hello and a currently authorized link, each side can send
one note before Seats. The receiver's single organisation writer validates
the named recipient and syncs one `msg.peer_received` fact. Its sequence is
the local inbox ID. That same fact drives `(authenticated host, sender-local
ID)` dedup and scheduling of the guarded `[mN] Read: atm inbox --id mN` line.
The note body is never pasted by the scheduler. Identical retries acknowledge
the same committed ID; conflicting reuse and definitive validation refusals
are negative. Unavailable or uncertain writes release neither a positive nor
a terminal negative. An uncertain append invalidates the writer until replay.

A receipt matching the sent ID and authenticated peer is handed to the
retained outbox worker after a device check. It is synced before the later
Seats step, so failure publishing a directory snapshot is not a receipt
failure. The receipt only means durable acceptance, not pane delivery,
reading, or model execution. A definite negative retires the entry without
calling it accepted.

The journal under `ATM_STATE_DIR/peer-outbound` permits 128 pending notes
that each fit one encoded frame. It does not reroute pending entries when
the host pair changes. History, including receive dedup identity, does not
compact; there is no cleanup API or application-level idempotency token for
a local send. An interrupted local write may already have committed: do not
blindly repeat it.

Sealed paired CLI verification uses two private TUN links and tmux 3.8 on
x86_64 (`tests/run_peer_pair.sh target/debug mail` with feature-enabled debug
binaries). The receiver's scheduler reads the same stored guarded reference
before restart, after replay, and after reconnect. This is not a model-harness
receipt, an exactly-once pane delivery guarantee, or a deployment check.
