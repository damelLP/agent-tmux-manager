//! Message storage, delivery and scheduler callbacks shared by workers and routing.
use super::{load, Handle};
use crate::{incident::Incident, pulse::Pulse, store::Store, track::Facts};
use atm_core::{
    address::{Address, AddressKind},
    id::MessageId,
    limits::MAX_LINE,
    message::{Draft, Message},
    paths::Paths,
    render::{self, FiringNow},
};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

#[derive(Clone)]
pub struct Ctx {
    /// Only daemon workers coordinate process replacement. Standalone delivery has no supervisor.
    pub daemon: std::sync::Weak<crate::daemon::Daemon>,
    pub paths: Paths,
    pub store: Arc<Store>,
    /// Full path of this daemon's `atm`.
    pub atm: PathBuf,
    pub timeout: Duration,
    pub delivery: Delivery,
    /// Moved on whenever what the thread shows changes.
    pub changed: Arc<Pulse>,
    /// The scheduler: it decides what a firing's turn end means.
    pub firings: Arc<dyn Firings>,
}

impl Ctx {
    /// Only the Unix owner can give the harness a bare slash command. Relayed text goes through the
    /// normal message renderer, including after a restart or removal.
    pub(super) fn command<'a>(&self, message: &'a Message) -> Option<&'a str> {
        let command = message.command()?;
        let Address::Person(name) = &message.from else {
            return None;
        };
        self.daemon
            .upgrade()
            .is_none_or(|d| d.people().is_owner(name))
            .then_some(command)
    }
}

/// Couples the routing gate with its delivery callback so workers publish a stored message
/// in the same critical section that appends it.
#[derive(Clone)]
pub struct Delivery {
    gate: Arc<Mutex<()>>,
    publish: Arc<dyn Fn(&Message) + Send + Sync>,
}

impl Delivery {
    pub fn new(publish: impl Fn(&Message) + Send + Sync + 'static) -> Self {
        Self::with_gate(Arc::default(), publish)
    }

    pub(in crate::daemon) fn with_gate(
        gate: Arc<Mutex<()>>,
        publish: impl Fn(&Message) + Send + Sync + 'static,
    ) -> Self {
        Self {
            gate,
            publish: Arc::new(publish),
        }
    }

    /// Runs an operation at one routing cut, including recovery snapshots taken by a worker.
    pub fn synchronized<R>(&self, operation: impl FnOnce() -> R) -> R {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        operation()
    }

    fn post(&self, append: impl FnOnce() -> io::Result<Option<Message>>) -> io::Result<()> {
        self.synchronized(|| {
            if let Some(message) = append()? {
                (self.publish)(&message);
            }
            Ok(())
        })
    }
}

/// What the end of a firing's turn sends (scheduling design goals 2 and 9).
#[derive(Debug, PartialEq, Eq)]
pub enum FiringEnd {
    /// What any turn's end sends: the final text, to the schedule's `for`.
    AsUsual,
    /// Nothing here: the firing is tried again, or the notice its end owes is the scheduler's to store.
    Nothing,
}

/// A notice about a firing, from the seat it woke: to its `for`, answering the firing when it was stored.
#[derive(Debug, PartialEq, Eq)]
pub struct FiringNotice {
    pub to: Address,
    pub reply_to: Option<MessageId>,
    pub body: String,
}

/// The scheduler, as an agent's thread sees it.
pub trait Firings: Send + Sync {
    /// Firing `message` is still to be given to the agent: false once its schedule ended it (an end read again
    /// after a restart), moved on to another try, was removed or paused.
    fn wanted(&self, message: &Message) -> bool;
    /// A firing started a turn.
    fn taken(&self, message: &Message);
    /// A firing's turn ended. `by` interrupted it; an `error` or an empty text is a failed try.
    fn ended(
        &self,
        message: &Message,
        text: &str,
        error: Option<&str>,
        by: Option<&Address>,
        cost: Option<f64>,
    ) -> FiringEnd;
    /// The run of `seat` has gone holding the firings `held`: `stopped`, someone stopped it; otherwise it exited
    /// on its own. The notices this owes are the scheduler's to store.
    fn gone(&self, seat: &str, stopped: bool, held: &[MessageId]);
    /// What a firing's line says that is worked out as it is written.
    fn now(&self, message: &Message) -> Option<FiringNow>;
    /// A seat's live schedules, one line each, for its brief.
    fn lines(&self, seat: &str) -> Vec<String>;
}

/// No scheduler: a firing's turn ends as any other.
pub struct NoFirings;

impl Firings for NoFirings {
    fn wanted(&self, _: &Message) -> bool {
        true
    }
    fn taken(&self, _: &Message) {}
    fn ended(
        &self,
        _: &Message,
        _: &str,
        _: Option<&str>,
        _: Option<&Address>,
        _: Option<f64>,
    ) -> FiringEnd {
        FiringEnd::AsUsual
    }
    fn gone(&self, _: &str, _: bool, _: &[MessageId]) {}
    fn now(&self, _: &Message) -> Option<FiringNow> {
        None
    }
    fn lines(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

pub(super) struct Inbox<'a> {
    pub(super) ctx: &'a Ctx,
    pub(super) me: &'a Address,
}

impl Facts for Inbox<'_> {
    fn message(&self, id: &MessageId) -> Option<Message> {
        self.ctx.store.get(id)
    }
    fn answered(&self, id: &MessageId) -> bool {
        self.ctx.store.answered_by(id, self.me)
    }
    fn wanted(&self, message: &Message) -> bool {
        self.ctx.firings.wanted(message)
    }
    fn is_command(&self, message: &Message) -> bool {
        self.ctx.command(message).is_some()
    }
}

/// Stores `me`'s answer to message `id`, once: a notice, or else the final text of the turn `id` started. One
/// answer also settles any attached additions. It goes to `id`'s sender, or for a firing to the schedule's `for`.
/// A successful no-reply marker to an agent is silent unless a blocking or waiting send still needs an answer.
pub(in crate::daemon) fn respond(
    ctx: &Ctx,
    me: &Address,
    id: &MessageId,
    body: String,
    notice: bool,
    also_answers: Vec<MessageId>,
) -> io::Result<()> {
    if let Some(m) = ctx.store.get(id).filter(|m| !m.withdrawn) {
        // Rule C: output can be replayed after a reply reached the store but before we saved the cursor.
        // Never a blocker: nobody typed --blocker. It is delivered urgently if `m` was one (`Message::urgent`).
        // Finish the accepted turn even if its sender was removed mid-turn. The answer belongs in history;
        // the bridge, not atmd, decides whether it can still forward it.
        ctx.delivery.post(|| {
            let to = m.answer_to();
            let (body, notice) =
                if !notice && to.kind() == AddressKind::Agent && body.trim() == render::NO_REPLY {
                    // The tracker groups only blockers from the starter's sender. Already answered additions
                    // don't need a notice, and the store will omit them from the grouped answer.
                    let owes_blocker =
                        m.blocker || also_answers.iter().any(|id| !ctx.store.answered_by(id, me));
                    let waiting = || {
                        ctx.daemon
                            .upgrade()
                            .is_some_and(|d| d.router().has_waiter(ctx.store.original(m.id)))
                    };
                    if !owes_blocker && !waiting() {
                        return Ok(None);
                    }
                    (render::no_answer(&me.to_string(), None), true)
                } else {
                    (body, notice)
                };
            ctx.store.append_answer(
                Draft {
                    firing: None,
                    from: me.clone(),
                    to: to.clone(),
                    body,
                    reply_to: Some(m.id),
                    blocker: false,
                    fyi: false,
                    notice,
                    final_text: !notice,
                    sent_at: None,
                },
                also_answers,
            )
        })?;
    }
    Ok(())
}

/// `stopped`: someone stopped the agent; otherwise it exited on its own. A firing it held is the scheduler's to
/// settle: retried after an exit, ended after a stop (scheduling design goal 7).
pub fn gone(ctx: &Ctx, id: &atm_core::id::AgentId, handle: Option<Handle>, stopped: bool) {
    if let Some(handle) = handle {
        handle.halt_worker(true);
    }
    if let Err(error) = finish_gone(ctx, id, stopped) {
        eprintln!("{id}: could not finish delivery cleanup: {error}");
    }
}

fn finish_gone(ctx: &Ctx, id: &atm_core::id::AgentId, stopped: bool) -> io::Result<()> {
    let path = ctx.paths.delivery(id);
    let _ = fs::remove_file(path.with_file_name("turns"));
    let mut firings = Vec::new();
    let owed = answer_owed(ctx, id, &path, &mut firings);
    // Asked whatever happened above, even with no saved state: a stop ends the seat's firings, held by this run
    // or not, so atmd does not start the seat again for them.
    ctx.firings.gone(id, stopped, &firings);
    owed?;
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[derive(Default)]
struct PendingForSender {
    unanswered: Vec<(MessageId, bool)>,
    fyis: Vec<MessageId>,
}

/// Tells senders what the gone run did not answer or take, and collects the firings it held.
fn answer_owed(ctx: &Ctx, id: &str, path: &Path, firings: &mut Vec<MessageId>) -> io::Result<()> {
    let me = &Address::Agent(id.into());
    let Some(saved) = load(path)? else {
        return Ok(());
    };
    ctx.delivery.synchronized(|| {
        let facts = Inbox { ctx, me };
        let unseen = ctx
            .store
            .after(saved.tracker.mark())
            .into_iter()
            .filter(|m| {
                &m.to == me && !m.withdrawn && (m.wants_answer() || m.fyi) && m.firing.is_none()
            });
        let untaken_fyis = saved
            .tracker
            .untaken()
            .into_iter()
            .filter_map(|id| ctx.store.get(&id).filter(|m| m.fyi && !m.withdrawn));
        // A racing send whose offer failed may already have written a stop notice under the gate.
        // Gather those answers in one pass rather than scanning the whole log for each pending ID.
        let mut answered = HashSet::new();
        ctx.store.each(&mut |m| {
            if !m.withdrawn && &m.from == me {
                answered.extend(m.answer_ids().copied());
            }
        });
        let unsettled = untaken_fyis
            .chain(unseen)
            .filter(|m| !answered.contains(&m.id));
        let owed = saved
            .tracker
            .owed(&facts)
            .into_iter()
            .filter_map(|id| ctx.store.get(&id));
        let mut by_sender: HashMap<Address, PendingForSender> = HashMap::new();
        for message in owed.chain(unsettled) {
            if message.firing.is_some() {
                firings.push(message.id);
            } else {
                let pending = by_sender.entry(message.from).or_default();
                if message.fyi {
                    pending.fyis.push(message.id);
                } else {
                    pending.unanswered.push((message.id, message.blocker));
                }
            }
        }
        for (to, mut pending) in by_sender {
            pending.unanswered.sort_unstable();
            pending.unanswered.dedup();
            pending.fyis.sort_unstable();
            pending.fyis.dedup();
            post_stop_notices(ctx, id, me, to, pending)?;
        }
        Ok(())
    })
}

fn post_stop_notices(
    ctx: &Ctx,
    agent: &str,
    from: &Address,
    to: Address,
    pending: PendingForSender,
) -> io::Result<()> {
    let pending = pending
        .unanswered
        .into_iter()
        .map(|(id, blocker)| (id, Some(blocker)))
        .chain(pending.fyis.into_iter().map(|id| (id, None)));
    if !to.is_local() {
        for (id, request) in pending {
            let body = if request.is_some() {
                render::stopped(agent)
            } else {
                render::stopped_with_fyi(agent)
            };
            post_stop_notice(ctx, from, &to, id, body, Vec::new())?;
        }
        return Ok(());
    }
    // Leave half a line for the request ID and room for the fixed notice text, addresses and envelope.
    const IDS_BUDGET: usize = MAX_LINE / 2 - 1024;
    let mut pending = pending.peekable();
    loop {
        let (mut unanswered, mut fyis, mut blocker) = (Vec::new(), Vec::new(), None);
        let mut bytes = 0;
        while let Some((id, kind)) = pending.next_if(|(id, _)| {
            // Each ID appears in the body (with ", ") and as JSON (quoted, with a comma).
            let id_len = id.number().ilog10() as usize + 2; // the 'm' and at least one digit
            let next = bytes + 2 * id_len + 5;
            if next > IDS_BUDGET {
                return false;
            }
            bytes = next;
            true
        }) {
            if let Some(is_blocker) = kind {
                unanswered.push(id);
                if is_blocker {
                    blocker.get_or_insert(id);
                }
            } else {
                fyis.push(id);
            }
        }
        // Anchor on a blocker first to keep this notice urgent; otherwise prefer a request.
        let Some(about) = blocker.or_else(|| unanswered.first().or_else(|| fyis.first()).copied())
        else {
            return Ok(());
        };
        let body = render::stopped_with_pending(agent, &unanswered, &fyis);
        let also = unanswered
            .into_iter()
            .chain(fyis)
            .filter(|id| *id != about)
            .collect();
        post_stop_notice(ctx, from, &to, about, body, also)?;
    }
}

fn post_stop_notice(
    ctx: &Ctx,
    from: &Address,
    to: &Address,
    about: MessageId,
    body: String,
    also: Vec<MessageId>,
) -> io::Result<()> {
    if let Some(notice) = ctx.store.append_answer(
        Draft {
            firing: None,
            from: from.clone(),
            to: to.clone(),
            body,
            reply_to: Some(about),
            blocker: false,
            fyi: false,
            notice: true,
            final_text: false,
            sent_at: None,
        },
        also,
    )? {
        (ctx.delivery.publish)(&notice);
    }
    Ok(())
}

/// Stores `notice` about a firing from `me`, and hands it on. Never the "already answered" rule of a final text: a
/// reply the seat sent in mid-turn does not stand for a failed, stopped or interrupted firing.
pub(in crate::daemon) fn tell_owed(
    ctx: &Ctx,
    me: &Address,
    notice: FiringNotice,
) -> io::Result<()> {
    ctx.delivery
        .post(|| ctx.store.append(notice_draft(me, notice)).map(Some))
}

pub(super) fn tell_incident(
    ctx: &Ctx,
    me: &Address,
    notice: FiringNotice,
    incident: Incident,
) -> io::Result<()> {
    ctx.delivery.post(|| {
        ctx.store
            .append_incident_notice(notice_draft(me, notice), incident)
    })
}

fn notice_draft(me: &Address, notice: FiringNotice) -> Draft {
    Draft {
        from: me.clone(),
        to: notice.to,
        body: notice.body,
        reply_to: notice.reply_to,
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
        firing: None,
        sent_at: None,
    }
}

/// Stores a notice about a firing from `me`, and hands it on: as the answer to the firing when it points at one.
pub(in crate::daemon) fn tell(ctx: &Ctx, me: &Address, notice: FiringNotice) -> io::Result<()> {
    if let Some(id) = &notice.reply_to {
        return respond(ctx, me, id, notice.body, true, Vec::new());
    }
    tell_owed(ctx, me, notice)
}
