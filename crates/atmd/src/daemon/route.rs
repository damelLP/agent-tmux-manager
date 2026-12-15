//! send, quiet and waiting; `deliver` hands a stored message to a waiting command or its recipient.
//!
//! Every agent's thread and every request here stores a message and tells its recipient about it (`offer` or
//! `skip`) as one step, under the routing gate. Locks are taken in one order: the gate, then
//! `waiters`, then `agents`. Nothing waits, joins a thread or writes to a client while it holds the gate.

use super::channel::{voice_refused, Scoped};
use super::peer::Outbound;
use super::{agent, internal, invalid_params, not_found, refused, Caller, Daemon, Reply};
use crate::{attachments, harness, images, store::Store};
use atm_core::address::{Address, AddressKind};
use atm_core::id::{AgentId, MessageId, ValidId};
use atm_core::limits::MAX_BODY;
use atm_core::message::{Draft, Message};
use atm_core::registry::Record;
use atm_core::render;
use atm_protocol::{code, Answer, PeerHold, QuietParams, QuietResult, SendParams, Sent, WireError};
use std::collections::HashMap;
use std::io;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often a waiting send looks for a client that has hung up.
const POLL: Duration = Duration::from_millis(250);

/// The most agent messages in a row a thread holds: an agent's `--reply-to` send that would add one more is
/// refused. One value for everyone.
pub const THREAD_CAP: usize = 8;

/// Owns the locks that order append, waiter handoff and publication to an agent.
#[derive(Default)]
pub(super) struct Router {
    gate: Arc<Mutex<()>>,
    waiters: Mutex<HashMap<MessageId, mpsc::Sender<Message>>>,
    agents: Mutex<HashMap<String, agent::Handle>>,
}

impl Router {
    pub(super) fn synchronized<R>(&self, operation: impl FnOnce() -> R) -> R {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        operation()
    }

    /// The endpoint belongs to one generation. Callers never hold the map lock while using it.
    pub(super) fn agent(&self, id: &str) -> Option<agent::AgentRun> {
        self.agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .map(|handle| handle.endpoint().clone())
    }

    /// Whether a `--wait` sender is still listening, even if the message was not a blocker. Call under the gate.
    pub(super) fn has_waiter(&self, original: MessageId) -> bool {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&original)
    }

    /// Look up and append an occurrence under the same routing gate as a worker's recovery cut. A new
    /// one is appended only if `admit` allows it under that gate; one already stored was admitted.
    pub(super) fn store_firing(
        &self,
        store: &Store,
        from: Address,
        seat: Address,
        text: String,
        mark: atm_core::message::Firing,
        admit: impl FnOnce() -> Result<(), WireError>,
    ) -> io::Result<Result<Message, WireError>> {
        let _route = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut found = None;
        store.each(&mut |m| {
            let same = m.firing.as_ref().is_some_and(|f| {
                f.schedule == mark.schedule && f.due == mark.due && f.attempt == mark.attempt
            });
            if same && m.to == seat {
                found = Some(m.clone());
            }
        });
        if let Some(message) = found {
            return Ok(Ok(message));
        }
        if let Err(error) = admit() {
            return Ok(Err(error));
        }
        store
            .append(Draft {
                from,
                to: seat,
                body: text,
                reply_to: None,
                blocker: false,
                fyi: false,
                notice: false,
                final_text: false,
                firing: Some(mark),
                sent_at: None,
            })
            .map(Ok)
    }
}

pub(super) fn ctx(d: &Arc<Daemon>) -> agent::Ctx {
    let daemon = Arc::clone(d);
    agent::Ctx {
        daemon: Arc::downgrade(d),
        paths: d.config().paths.clone(),
        store: Arc::clone(d.store()),
        atm: d.config().atm_exe.clone(),
        timeout: d.config().limits.timeout,
        delivery: agent::Delivery::with_gate(Arc::clone(&d.router().gate), move |message| {
            route(&daemon, message);
        }),
        changed: d.changed(),
        firings: Arc::clone(d.schedules()) as Arc<dyn agent::Firings>,
    }
}

/// A no-turn schedule sends its text as a final answer so it cannot bounce. A skip is a new notice
/// and must pass reach at delivery, including after a restart between the diary save and payment.
pub(super) fn scheduled_message(
    d: &Daemon,
    from: Address,
    to: Address,
    body: String,
    skip_notice: bool,
) -> io::Result<()> {
    d.router().synchronized(|| {
        if skip_notice {
            if let Err(error) = authorize_pair(d, &from, &to) {
                eprintln!(
                    "atmd: not delivering a schedule skip from {from} to {to}: {}",
                    error.message
                );
                return Ok(());
            }
        }
        let message = d.store().append(Draft {
            from,
            to,
            body,
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: skip_notice,
            final_text: !skip_notice,
            firing: None,
            sent_at: None,
        })?;
        route(d, &message);
        Ok(())
    })
}

/// Starts the thread of a running agent and keeps its handle, if its harness can be messaged. `fresh`: the
/// agent has just been started, so all of its output is new.
pub(super) fn attach(d: &Arc<Daemon>, record: &Record, fresh: bool) {
    // Status lists every running agent, messaged or not.
    d.changed().bump();
    let dialect = match harness::recorded_harness(&record.harness) {
        Ok(harness) => harness.and_then(harness::dialect),
        Err(reason) => {
            eprintln!("atmd: cannot attach {}: {reason}", record.id);
            return;
        }
    };
    let Some(dialect) = dialect else { return };
    // Under the gate no message is stored between the thread taking its place in the store and its handle
    // being here to be offered the next one.
    let _route = d
        .router()
        .gate
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut agents = d
        .router()
        .agents
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let old = agents.remove(record.id.as_str());
    let handle = agent::spawn_after(ctx(d), record, dialect, fresh, old);
    agents.insert(record.id.to_string(), handle);
}

/// Ends the thread of an agent that has stopped, and tells every sender it still owed an answer. `stopped`: a
/// person or a `manage` agent stopped it, as opposed to its exiting on its own.
pub(super) fn detach(d: &Arc<Daemon>, id: &atm_core::id::AgentId, stopped: bool) {
    let router = d.router();
    let handle = {
        let _gate = router.gate.lock().unwrap_or_else(PoisonError::into_inner);
        router
            .agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id.as_str())
    };
    agent::gone(&ctx(d), id, handle, stopped);
    d.changed().bump();
}

/// Routes a message appended under the gate to a waiting sender or to its intended recipient.
/// False means an agent recipient has no active delivery thread.
fn route(d: &Daemon, message: &Message) -> bool {
    if message.history_only() {
        return true;
    }
    if let Some(asked) = message
        .reply_to
        .as_ref()
        // A received reply must enter an agent through turn delivery, never as a tool result.
        .filter(|_| message.received_peer().is_none() || !matches!(message.to, Address::Agent(_)))
        .filter(|asked| answers(d, message, asked))
    {
        let original = d.store().original(*asked);
        let others: Vec<_> = message
            .also_answers
            .iter()
            .map(|id| d.store().original(*id))
            .collect();
        // A waiting send takes its place away under this lock, so the answer is in its channel before it
        // leaves, or it finds no channel here. A grouped answer can settle other sends from the same sender too.
        let mut waiters = d
            .router()
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut taken = false;
        for original in std::iter::once(original).chain(others) {
            taken |= waiters
                .remove(&original)
                .is_some_and(|waiter| waiter.send(message.clone()).is_ok());
        }
        if taken {
            if let Address::Agent(id) = &message.to {
                if let Some(handle) = d.router().agent(id) {
                    handle.skip(message.number());
                }
            }
            return true;
        }
    }
    match &message.to {
        Address::Agent(id) => d
            .router()
            .agent(id)
            .is_some_and(|handle| handle.offer(message)),
        // Stored, and nothing more: people read theirs with history.
        Address::Person(_) | Address::Group(_) | Address::Remote(_) => true,
    }
}

/// `message` answers `asked`: its sender was `asked`'s recipient.
fn answers(d: &Daemon, message: &Message, asked: &MessageId) -> bool {
    d.store()
        .get(asked)
        .is_some_and(|asked| asked.to == message.from)
}

/// A reply taken for a waiting command whose client has gone is for the sender's input after all. `route`
/// told the sender's thread to skip it, and an offer of a skipped message is ignored, so it is restored.
fn hand_back(d: &Daemon, reply: &Message) {
    let _route = d
        .router()
        .gate
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Address::Agent(id) = &reply.to {
        if let Some(handle) = d.router().agent(id) {
            handle.restore(reply);
        }
    }
}

pub fn send(
    d: &Arc<Daemon>,
    caller: &Caller,
    params: SendParams,
    out: &mut Reply,
) -> io::Result<()> {
    if let Some(why) = params.fyi_conflict() {
        return out.error(invalid_params(why));
    }
    if params.sent_at.is_some() && !matches!(caller, Caller::Person(_)) {
        return out.error(refused("only the owner can use --sent-at"));
    }
    if let Some(id) = &params.edits {
        return match edit(d, caller, id, &params) {
            Ok(message) => out.result(&Sent {
                id: message.id,
                to: message.to.to_string(),
                waiting: false,
                queued: None,
            }),
            Err(error) => out.error(error),
        };
    }
    let from = match sender(d, caller, params.as_.as_deref()) {
        Ok(from) => from,
        Err(error) => return out.error(error),
    };
    deliver(d, from, params, Some(caller), None, out)
}

/// A scoped channel's send: as one of its people, and nothing but a plain message. Who it is from comes from the
/// channel's own settings and the people list, never from the request alone: `--as` only picks among them.
pub(super) fn send_as(
    d: &Arc<Daemon>,
    channel: &Scoped,
    params: SendParams,
    out: &mut Reply,
) -> io::Result<()> {
    match channel_sender(d, channel, &params) {
        Ok(from) => deliver(d, from, params, None, None, out),
        Err(error) => out.error(error),
    }
}

/// An owner-voice channel may relay a plain message and its attachments to a local agent,
/// optionally as a listed guest and with the original timestamp.
pub(super) fn send_voice(
    d: &Arc<Daemon>,
    channel: &Scoped,
    owner: &ValidId,
    as_guest: bool,
    params: SendParams,
    out: &mut Reply,
) -> io::Result<()> {
    if !plain_channel_send(&params) || params.reply_to.is_some() || as_guest != params.as_.is_some()
    {
        return out.error(voice_refused());
    }
    if !matches!(
        params.to.as_deref().map(Address::parse_wire),
        Some(Ok(Address::Agent(_)))
    ) {
        return out.error(voice_refused());
    }
    let from = if let Some(as_) = &params.as_ {
        match guest_sender(d, channel, as_) {
            Ok(from) => from,
            Err(error) => return out.error(error),
        }
    } else {
        Address::Person(owner.to_string())
    };
    deliver(d, from, params, None, Some(channel), out)
}

fn plain_channel_send(params: &SendParams) -> bool {
    !(params.blocker || params.wait || params.fyi || params.edits.is_some())
}

fn channel_sender(d: &Daemon, channel: &Scoped, params: &SendParams) -> Result<Address, WireError> {
    if !plain_channel_send(params) || !params.images.is_empty() || !params.files.is_empty() {
        return Err(refused(format!(
            "channel '{}' sends plain messages only: no --blocker, --wait, --fyi, --edits or attachments",
            channel.name
        )));
    }
    // No fallback: a channel has no address of its own to send from.
    let as_ = params.as_.as_deref().ok_or_else(|| {
        refused(format!(
            "channel '{}' sends only with --as one of its people",
            channel.name
        ))
    })?;
    let from = guest_sender(d, channel, as_)?;
    // A follow-up goes to the other side of the message it points at, so the person must be a side of it:
    // otherwise naming someone else's message would pick the recipient.
    if let Some(id) = &params.reply_to {
        let earlier = id.parse().ok().and_then(|id| d.store().get(&id));
        if !earlier
            .is_some_and(|m| channel.can_read(d, &m, None) && (m.from == from || m.to == from))
        {
            return Err(refused(format!("{id} is not a message to or from {from}")));
        }
    }
    Ok(from)
}

fn guest_sender(d: &Daemon, channel: &Scoped, as_: &str) -> Result<Address, WireError> {
    let from = as_.parse::<Address>().map_err(invalid_params)?;
    if !channel.speaks_for(d, &from) {
        return Err(refused(format!(
            "channel '{}' may not speak as {from}: not a listed person on its people line",
            channel.name
        )));
    }
    Ok(from)
}

/// Stores and routes a message from `from`, already known to be who the caller may send as.
fn deliver(
    d: &Arc<Daemon>,
    from: Address,
    params: SendParams,
    caller: Option<&Caller>,
    channel: Option<&Scoped>,
    out: &mut Reply,
) -> io::Result<()> {
    let (to, earlier) = match recipient(d, &from, &params, caller) {
        Ok(found) => found,
        Err(error) => return out.error(error),
    };
    let source = attachments::AttachmentSource(channel.and_then(|c| c.attachments.as_ref()));
    let images = match images::read(&params.body, &params.images, source) {
        Ok(images) => images,
        Err(why) => return out.error(invalid_params(why)),
    };
    let files = match attachments::Staged::copy(
        &d.config().paths.message_images(),
        &params.files,
        source,
    ) {
        Ok(files) => files,
        Err(error) => return out.error(invalid_params(error)),
    };
    // `blocker` is urgency only: a person's message from a talk pane is urgent and does not wait.
    let waiting = params.wait;
    // A person can interrupt a wait. An agent's command must return before its harness gives up on it, and
    // that is also what frees two agents that ask each other at the same moment.
    let limit = matches!(from, Address::Agent(_)).then_some(d.config().limits.wait_limit);
    let draft = Draft {
        firing: None,
        from,
        to,
        body: params.body,
        reply_to: earlier.map(|earlier| earlier.id),
        // Only what its sender typed: an answer to a blocker is urgent at delivery (`Message::urgent`).
        blocker: params.blocker,
        fyi: params.fyi,
        notice: false,
        final_text: false,
        sent_at: params.sent_at,
    };
    let posted = post(
        d,
        draft,
        waiting,
        &images,
        files.as_ref(),
        channel.map(|c| &c.name),
    );
    let Posted {
        message,
        waiter,
        queued,
    } = match posted {
        Ok(posted) => posted,
        Err(error) => return out.error(error),
    };
    let sent = Sent {
        id: message.id,
        to: message.to.to_string(),
        waiting,
        queued,
    };
    // `post` has already copied every attachment durably. Chat may unlink the source after this reply.
    let written = out.result(&sent);
    match waiter {
        Some(waiter) => waiter.attend(written, limit, out),
        None => written,
    }
}

/// An edit is executed by the recipient's worker, not a client thread reading a stale status snapshot.
pub(super) struct Edit {
    pub id: MessageId,
    pub from: Address,
    pub body: String,
    pub sent_at: Option<u64>,
}

fn edit(d: &Daemon, caller: &Caller, id: &str, params: &SendParams) -> Result<Message, WireError> {
    if params.to.is_some() || params.reply_to.is_some() {
        return Err(invalid_params(
            "use --edits instead of a NAME or --reply-to",
        ));
    }
    if params.as_.is_some() || params.wait {
        return Err(invalid_params(
            "an edit cannot use --as or wait for an answer",
        ));
    }
    if !params.images.is_empty() {
        return Err(refused("a message with pictures can't be edited"));
    }
    if !params.files.is_empty() {
        return Err(refused("an edit cannot attach files"));
    }
    sendable(&params.body)?;
    let edit = Edit {
        id: id.parse().map_err(invalid_params)?,
        from: caller.address(),
        body: params.body.clone(),
        sent_at: params.sent_at,
    };
    let answer = {
        let _gate = d
            .router()
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let agent = edit_target(d, &edit)?;
        d.router()
            .agent(&agent)
            .and_then(|run| run.edit(edit))
            .ok_or_else(|| refused(format!("{agent} is not accepting edits")))?
    };
    // The worker takes the same gate to commit the edit. Never wait for it while holding it.
    answer
        .recv()
        .map_err(|_| refused("the recipient stopped before it could edit the message"))?
}

/// Checked again at the worker's routing cut, before any withdrawal or append.
pub(super) fn edit_target(d: &Daemon, edit: &Edit) -> Result<String, WireError> {
    let old = d
        .store()
        .get(&edit.id)
        .ok_or_else(|| not_found(format!("no message '{}'", edit.id)))?;
    if old.from != edit.from {
        return Err(refused(format!("{} is not yours", edit.id)));
    }
    if !old.to.is_local() {
        return Err(refused("a message to another install cannot be edited"));
    }
    let Address::Agent(agent) = &old.to else {
        return Err(refused(format!("{} was not sent to an agent", edit.id)));
    };
    if old.withdrawn {
        return Err(refused(format!("{} is already withdrawn", edit.id)));
    }
    if !old.images.is_empty() {
        return Err(refused(format!(
            "{} has pictures and can't be edited",
            edit.id
        )));
    }
    if !old.files.is_empty() {
        return Err(refused(format!(
            "{} has file attachments and can't be edited",
            edit.id
        )));
    }
    if old.fyi && atm_core::message::slash_line(&edit.body).is_some() {
        return Err(refused(
            "an FYI edit cannot be a bare slash command; send the command separately without --fyi",
        ));
    }
    if old.notice || old.final_text || old.firing.is_some() {
        return Err(refused(format!(
            "{} was sent automatically and can't be edited",
            edit.id
        )));
    }
    authorize_pair(d, &edit.from, &old.to)?;
    Ok(agent.clone())
}

pub(super) fn already_taken(id: MessageId) -> WireError {
    WireError::new(code::ALREADY_TAKEN, format!("{id} has already been taken"))
}

struct Posted<'a> {
    message: Message,
    waiter: Option<Waiter<'a>>,
    queued: Option<String>,
}

/// Stores a new message and hands it on, with its waiter in place before anything can answer it.
fn post<'a>(
    d: &'a Daemon,
    draft: Draft,
    waiting: bool,
    images: &[images::Imported],
    files: Option<&attachments::Staged>,
    via_channel: Option<&ValidId>,
) -> Result<Posted<'a>, WireError> {
    let _gate = d
        .router()
        .gate
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // The owner can change reach while the request resolves a recipient or imports pictures. At this cut
    // either the message is stored and offered first, or the change is in force and the send is refused.
    let hold = authorize_pair(d, &draft.from, &draft.to)?;
    // Only a waiting send to the starting seat can queue. That admission difference can still confirm
    // a guessed recipient; the reason shown to an agent deliberately never confirms it in words.
    let starting = matches!(&hold, Some(PeerHold::Starting { recipient }) if recipient == &draft.to.to_string());
    let queued = match (&draft.to, hold) {
        (Address::Remote(remote), Some(hold)) => {
            let owner = matches!(&draft.from, Address::Person(name) if d.people().is_owner(name));
            Some(hold_reason(remote.peer(), hold, owner))
        }
        (Address::Agent(_) | Address::Person(_) | Address::Group(_), _)
        | (Address::Remote(_), None) => None,
    };
    if let Some(why) = queued.as_deref().filter(|_| waiting && !starting) {
        return Err(refused(format!(
            "{why}; send without --blocker to queue it"
        )));
    }
    let message = d
        .store()
        .append_attachments(draft, images, files, via_channel.cloned())
        .map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput {
                invalid_params(error)
            } else {
                internal(error)
            }
        })?;
    let waiter = waiting.then(|| Waiter::new(d, &message.id));
    hand_on(d, &message).map_err(internal)?;
    Ok(Posted {
        message,
        waiter,
        queued,
    })
}

/// Under the routing gate, offer a stored message and record a stop notice if the thread has gone.
/// A notice or final text from a peer never gets a notice back.
pub(super) fn hand_on(d: &Daemon, message: &Message) -> io::Result<()> {
    if route(d, message) || (!message.from.is_local() && !(message.wants_answer() || message.fyi)) {
        return Ok(());
    }
    let recipient = message.to.to_string();
    let body = if !message.fyi {
        render::stopped(&recipient)
    } else if message.from.is_local() {
        render::stopped_with_pending(&recipient, &[], &[message.id])
    } else {
        render::stopped_with_fyi(&recipient)
    };
    let notice = Draft {
        firing: None,
        from: message.to.clone(),
        to: message.from.clone(),
        body,
        reply_to: Some(message.id),
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
        sent_at: None,
    };
    if let Some(notice) = d.store().append_unless_answered(notice)? {
        route(d, &notice);
    }
    Ok(())
}

/// A failed peer delivery has the same answer path as a recipient's stop notice. Never answer a notice or
/// a final text, and never let a refusal overtake an answer already here.
pub(super) fn peer_notice(d: &Daemon, asked: &Message, body: String) -> io::Result<()> {
    d.router()
        .synchronized(|| peer_notice_under_gate(d, asked, body))
}

/// Call only under the routing gate.
pub(super) fn peer_notice_under_gate(d: &Daemon, asked: &Message, body: String) -> io::Result<()> {
    if !(asked.wants_answer() || asked.fyi) {
        return Ok(());
    }
    if let Some(notice) = d.store().append_unless_answered(Draft {
        // The peer address keeps the answer in its conversation and settles the waiter.
        // No origin is attached: rendering identifies this as a notice from this atm.
        from: asked.to.clone(),
        to: asked.from.clone(),
        body,
        reply_to: Some(asked.id),
        firing: None,
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
        sent_at: None,
    })? {
        route(d, &notice);
    }
    Ok(())
}

/// End the waits for a switched-off link. The caller holds the routing gate, so no new waiter or answer
/// overtakes these notices. Drop the waiter map lock before routing notices back through it.
pub(super) fn end_peer_waits(
    d: &Daemon,
    peer: &ValidId,
    through: u64,
    except: Option<MessageId>,
    body: &str,
) -> io::Result<()> {
    let mut ids: Vec<_> = d
        .router()
        .waiters
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .keys()
        .copied()
        .filter(|id| id.number() <= through && Some(*id) != except)
        .collect();
    ids.sort_unstable();
    let mut result = Ok(());
    for message in ids.into_iter().filter_map(|id| d.store().get(&id)) {
        if !matches!(&message.to, Address::Remote(to) if to.peer() == peer.as_str()) {
            continue;
        }
        if let Err(error) = peer_notice_under_gate(d, &message, body.to_owned()) {
            result = Err(error);
        }
    }
    result
}

/// Stores and hands on a message the daemon writes itself, under the same rules as any other.
pub(super) fn tell(d: &Daemon, draft: Draft) -> Result<Message, WireError> {
    post(d, draft, false, &[], None, None).map(|posted| posted.message)
}

fn sender(d: &Daemon, caller: &Caller, as_: Option<&str>) -> Result<Address, WireError> {
    let Some(as_) = as_ else {
        return Ok(caller.address());
    };
    if !matches!(caller, Caller::Person(_)) {
        return Err(refused("only the owner can use --as"));
    }
    let address = as_.parse::<Address>().map_err(invalid_params)?;
    let Address::Person(name) = &address else {
        return Err(invalid_params("give a listed person as --as @NAME"));
    };
    if !d.people().is_listed(name) {
        return Err(not_found(format!("no listed person '{address}'")));
    }
    Ok(address)
}

/// The address a send goes to and the message it points at, or why it cannot go.
fn recipient(
    d: &Daemon,
    from: &Address,
    params: &SendParams,
    caller: Option<&Caller>,
) -> Result<(Address, Option<Message>), WireError> {
    if params.files.is_empty() || !params.body.trim().is_empty() {
        sendable(&params.body)?;
    } else if params.body.len() > MAX_BODY {
        return Err(invalid_params("message too long"));
    }
    let (to, earlier) = match (&params.to, &params.reply_to) {
        (Some(to), None) => (Address::parse_wire(to).map_err(invalid_params)?, None),
        (None, Some(id)) => {
            let earlier = pointed_at(d, from, id)?;
            // For a firing the sides are the seat and the schedule's `for`, not its setter.
            let to = earlier.other_side(from).clone();
            (to, Some(earlier))
        }
        (Some(_), Some(_)) => return Err(invalid_params("give a NAME or --reply-to, not both")),
        (None, None) => return Err(invalid_params("give a NAME or --reply-to")),
    };
    if let Some(caller) = caller {
        caller.authorize_send(&to)?;
        if params.wait && matches!(caller, Caller::Agent(..)) && matches!(to, Address::Remote(_)) {
            return Err(refused("an agent cannot wait for a reply from another install because the reply must start its own turn; send plainly or use --blocker --no-wait"));
        }
    }
    authorize_pair(d, from, &to)?;
    if !params.files.is_empty() && !matches!(to, Address::Agent(_)) {
        return Err(refused("file attachments can only be sent to local agents"));
    }
    match &to {
        Address::Group(_) => return Err(refused("groups are not built yet")),
        Address::Person(_) => (),
        Address::Agent(id) => {
            let agent_id = id.parse().map_err(invalid_params)?;
            let record = agent_recipient(d, &agent_id).map_err(|error| match error {
                AgentRecipient::Missing => not_found(format!("no agent '{to}' is running")),
                AgentRecipient::Unmessageable(harness) => refused(format!(
                    "{to} runs on {harness}, which cannot be messaged yet"
                )),
                AgentRecipient::Unavailable(reason) => refused(reason),
                AgentRecipient::Starting => refused(format!("{to} is still starting; try again")),
                AgentRecipient::Internal(error) => internal(error),
            })?;
            // Old boxes have no mounted inbox. Refuse rather than deliver a path they cannot open.
            if !params.images.is_empty() && !d.config().paths.image_inbox(&record.id).is_dir() {
                return Err(invalid_params(format!(
                    "{id} was started before images were supported; restart it to send it pictures"
                )));
            }
            if !params.files.is_empty()
                && !record.unboxed
                && !d.config().paths.image_inbox(&record.id).is_dir()
            {
                return Err(refused(format!(
                    "{id} has no attachment inbox; restart it to send it files"
                )));
            }
        }
        Address::Remote(_) => {
            if !params.images.is_empty() {
                return Err(refused("pictures cannot be sent to another install"));
            }
        }
    }
    if &to == from {
        return Err(refused("that is you"));
    }
    Ok((to, earlier))
}

pub(super) enum AgentRecipient {
    Missing,
    Unmessageable(String),
    Unavailable(String),
    Starting,
    Internal(io::Error),
}

/// A running agent's record, with a messageable harness and a delivery thread.
pub(super) fn agent_recipient(d: &Daemon, id: &AgentId) -> Result<Record, AgentRecipient> {
    let record = d
        .registry()
        .get(id)
        .map_err(AgentRecipient::Internal)?
        .ok_or(AgentRecipient::Missing)?;
    let harness =
        harness::recorded_harness(&record.harness).map_err(AgentRecipient::Unavailable)?;
    if harness.and_then(harness::dialect).is_none() {
        return Err(AgentRecipient::Unmessageable(record.harness));
    }
    if d.router().agent(id.as_str()).is_none() {
        return Err(AgentRecipient::Starting);
    }
    Ok(record)
}

/// The message `id`, if `from` may point at it: `from` sent it or received it, and, for an agent, the thread
/// it ends is not full.
fn pointed_at(d: &Daemon, from: &Address, id: &str) -> Result<Message, WireError> {
    let earlier = id.parse().ok().and_then(|id| d.store().get(&id));
    let earlier = earlier.ok_or_else(|| not_found(format!("no message '{id}'")))?;
    if !earlier.involves(from) {
        return Err(refused(format!("{id} was neither sent by you nor to you")));
    }
    if matches!(from, Address::Agent(_)) && in_a_row(d, &earlier) >= THREAD_CAP {
        return Err(refused(format!(
            "the thread at {id} already has {THREAD_CAP} agent messages in a row; start a new message with \
             atm send NAME"
        )));
    }
    Ok(earlier)
}

/// How many agent messages in a row end at `last`: counted back through what each points at, up to the
/// thread's first message, stopping at a message a person sent. Final texts and notices count.
fn in_a_row(d: &Daemon, last: &Message) -> usize {
    let mut count = 0;
    let mut at = Some(last.clone());
    while let Some(message) = at {
        if message.from.kind() != AddressKind::Agent {
            break;
        }
        count += 1;
        // A message points only at an earlier one, so this ends; the number check keeps it so for any log.
        at = message
            .reply_to
            .as_ref()
            .and_then(|id| d.store().get(id))
            .filter(|earlier| earlier.number() < message.number());
    }
    count
}

/// A message must not be empty and is at most `MAX_BODY` bytes.
pub(super) fn sendable(body: &str) -> Result<(), WireError> {
    if body.is_empty() {
        return Err(invalid_params("nothing to send"));
    }
    if body.len() > MAX_BODY {
        return Err(invalid_params(format!(
            "message too long: {} bytes, limit {MAX_BODY}",
            body.len()
        )));
    }
    Ok(())
}

/// People are addresses, not necessarily callers: `who` only authenticates the owner's login.
fn is_person(d: &Daemon, name: &str) -> bool {
    d.people().is_owner(name) || d.people().is_listed(name)
}

/// An explicit send involving a listed person must respect reach. A paired install can reach the owner
/// directly; which agents it may reach is a separate setting. The final check runs under the routing gate.
/// Local automatic answers to accepted messages are kept.
pub(super) fn authorize_pair(
    d: &Daemon,
    from: &Address,
    to: &Address,
) -> Result<Option<PeerHold>, WireError> {
    if let Address::Remote(remote) = from {
        let allowed = match to {
            Address::Agent(agent) => d.peers().reaches(remote.peer(), agent),
            Address::Person(name) => d.people().is_owner(name),
            Address::Group(_) | Address::Remote(_) => false,
        };
        return if allowed {
            Ok(None)
        } else {
            Err(not_found("no recipient"))
        };
    }
    if let Address::Person(name) = from {
        if !d.people().is_owner(name) {
            if !is_person(d, name) {
                return Err(not_found(format!("no listed person '{from}'")));
            }
            if !matches!(to, Address::Agent(agent) if d.people().can_reach(name, agent)) {
                return Err(refused(format!("{from} may not reach {to}")));
            }
        }
    }
    if let Address::Remote(remote) = to {
        let hidden = || not_found(format!("no agent '{to}' is running"));
        let agent = match from {
            Address::Agent(id) => Some(id.as_str()),
            Address::Person(_) => None, // Listed people already failed the reach check above.
            Address::Group(_) | Address::Remote(_) => return Err(hidden()),
        };
        return match d.peers().outbound(remote.peer(), agent) {
            Outbound::Hidden => Err(hidden()),
            Outbound::Off(why) => Err(refused(format!("{} is off: {why}", remote.peer()))),
            Outbound::Ready(hold) => Ok(hold),
        };
    }
    if let Address::Person(name) = to {
        if !is_person(d, name) {
            return Err(not_found(format!("no person '{to}'")));
        }
        if let Address::Agent(agent) = from {
            if !d.people().is_owner(name) && !d.people().can_reach(name, agent) {
                return Err(refused(format!("{from} may not reach {to}")));
            }
        }
    }
    Ok(None)
}

fn hold_reason(peer: &str, hold: PeerHold, owner: bool) -> String {
    match hold {
        PeerHold::Unreachable { since } => format!(
            "{peer} is unreachable since {}",
            render::clock_time(since, &jiff::tz::TimeZone::system())
        ),
        PeerHold::Starting { recipient } if owner => format!("{recipient} is being started"),
        PeerHold::Starting { .. } => format!("delivery to {peer} waits behind an earlier message"),
        PeerHold::AtPeer => format!("delivery to {peer} is held at the peer"),
        PeerHold::Unsupported => format!("{peer} runs an atm that does not take messages yet"),
        PeerHold::LocalFailure => format!("delivery to {peer} is held by a local error"),
        PeerHold::Unknown => format!("delivery to {peer} is held for an unknown reason"),
    }
}

/// A waiting send's place in `waiters`, under the id of the message it sent.
struct Waiter<'a> {
    d: &'a Daemon,
    id: MessageId,
    replies: mpsc::Receiver<Message>,
}

impl<'a> Waiter<'a> {
    fn new(d: &'a Daemon, id: &MessageId) -> Waiter<'a> {
        let (tx, replies) = mpsc::channel();
        d.router()
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(*id, tx);
        Waiter {
            d,
            id: *id,
            replies,
        }
    }

    /// Stops waiting, and looks once more: a reply handed over before this is returned, and one that comes
    /// later finds no waiter and goes to the sender's input.
    fn leave(&self) -> Option<Message> {
        let mut waiters = self
            .d
            .router()
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiters.remove(&self.id);
        self.replies.try_recv().ok()
    }

    /// Waits for the reply and writes the send's second line. `sent` is how writing its first line went. Every
    /// way out leaves the reply with the client or in the sender's input.
    fn attend(
        self,
        sent: io::Result<()>,
        limit: Option<Duration>,
        out: &mut Reply,
    ) -> io::Result<()> {
        if sent.is_err() {
            self.abandon();
            return sent;
        }
        let end = limit.map(|limit| Instant::now() + limit);
        let reply = loop {
            let left = end.map(|end| end.saturating_duration_since(Instant::now()));
            let wait = left.map_or(POLL, |left| left.min(POLL));
            if let Ok(reply) = self.replies.recv_timeout(wait) {
                break Some(reply);
            }
            if end.is_some_and(|end| Instant::now() >= end) {
                break self.leave();
            }
            if out.hung_up() {
                self.abandon();
                return Ok(());
            }
        };
        let written = out.result(&Answer {
            reply: reply.clone(),
        });
        if let (Err(_), Some(reply)) = (&written, &reply) {
            // The client went before it could be told.
            hand_back(self.d, reply);
        }
        written
    }

    /// The client has gone: whatever reply is here already goes to the sender's input instead.
    fn abandon(&self) {
        if let Some(reply) = self.leave() {
            hand_back(self.d, &reply);
        }
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.d
            .router()
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

pub fn quiet(
    d: &Arc<Daemon>,
    from: Address,
    params: QuietParams,
    out: &mut Reply,
) -> io::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.map_or(0, |now| now.as_millis().try_into().unwrap_or(u64::MAX));
    let until = params.for_ms.map(|ms| now.saturating_add(ms));
    let asked = match &from {
        Address::Agent(id) => d
            .router()
            .agent(id)
            .is_some_and(|handle| handle.quiet(until)),
        Address::Person(_) | Address::Group(_) | Address::Remote(_) => false,
    };
    if asked {
        out.result(&QuietResult { until })
    } else {
        out.error(refused("only a running agent can ask for quiet"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::PeerAppend;

    #[test]
    fn a_received_reply_never_satisfies_an_agent_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let second = Duration::from_secs(1);
        let scheduler = super::super::schedule::Scheduler::open(
            dir.path().join("schedules.json"),
            second,
            second,
            second,
        )
        .unwrap();
        let d = Daemon::for_test(dir.path(), scheduler);
        let local = Address::Agent("caller".into());
        let remote = Address::parse_wire("reviewer@south").unwrap();
        let draft = Draft {
            from: local.clone(),
            to: remote.clone(),
            body: "ask".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            firing: None,
            sent_at: None,
        };
        let asked = d.store().append(draft.clone()).unwrap();
        let waiter = Waiter::new(&d, &asked.id);
        let origin = serde_json::from_value(serde_json::json!({
            "peer":"south", "store":"0123456789abcdef0123456789abcdef", "number":1,
        }))
        .unwrap();
        let PeerAppend::Stored(reply) = d
            .store()
            .append_peer(
                Draft {
                    from: remote.clone(),
                    to: local.clone(),
                    body: "peer reply".into(),
                    reply_to: Some(asked.id),
                    final_text: true,
                    ..draft.clone()
                },
                origin,
            )
            .unwrap()
        else {
            panic!("expected a stored received message")
        };
        // No delivery worker in this fixture. The reply is stored for delivery, not taken by the waiter.
        assert!(!route(&d, &reply));
        assert_eq!(waiter.replies.try_recv(), Err(mpsc::TryRecvError::Empty));
        let notice = d
            .store()
            .append(Draft {
                from: remote,
                to: local,
                body: "local delivery notice".into(),
                reply_to: Some(asked.id),
                notice: true,
                ..draft
            })
            .unwrap();
        assert!(route(&d, &notice));
        assert_eq!(waiter.replies.try_recv().unwrap().id, notice.id);
    }
}
