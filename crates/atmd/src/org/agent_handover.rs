//! Handover on command, and one note when a turn ends above the context line.
//!
//! `agent.handover` asks an agent to write its state to its memory file,
//! waits until that turn has ended and the file has changed, and clears the
//! session. It adds no way to type into a pane: the request is a message
//! delivered by the message runtime with all its guards, and the clear is
//! `agent.clear` with its own reservation, guards and cleanup. No reservation
//! is held while the agent saves, because delivery needs the pane.
//!
//! The watcher that sends the note, and that runs this handover itself for a
//! seat whose role file switches that on, is `agent_auto_handover`.
//!
//! # Steps, and what each refusal leaves behind
//!
//! | Step | Goes on when | Refused when |
//! |---|---|---|
//! | Admission | the agent is ready with a bound session, no handover of it runs, and its screen does not veto a clear | Preflight refusal queues no request; after dispatch a request may be queued or delivered even when handover fails; nothing is cleared. |
//! | Save requested | the request's delivery is confirmed | delivery failed for good, or the deadline: the request stays queued for reuse in the same session; leaving the session or the owner's give-up cancels it |
//! | Saving | the session is idle and the memory file, read after that turn end with no status change during the read, has changed | the turn ended and the file did not change or is not there; the deadline; the agent or its session went away |
//! | Saved | the same pane and session pass clear preflight, and every registry event since the save leaves the session idle | transient no-effect refusals are waited for, up to ten minutes; a session that works after its save, or registry events that were lost, end the handover as superseded; changes of identity and every post-effect error stop |
//! | Cleared | the new binding has the exact start-line receipt | otherwise the outcome does not claim resume, even though the command acknowledged clear |
//!
//! Admission asks the clear's own veto (`AgentScreen::clear_veto`: a harness
//! can show a safe editor and still be no place for a clear, as while a
//! background helper runs) on a capture of its own, before anything is
//! queued. A handover admitted there would spend its save turn and then wait
//! at the clear until the wait ran out. Only a positive read refuses:
//! a screen that could not be read refuses nothing, because the clear asks
//! again, and a harness with no such state is not captured.
//!
//! The wait at the clear types nothing and holds no reservation between
//! its looks, so it costs one capture every few seconds. Every clear attempt
//! gets `agent.clear`'s longest timeout of its own.
//!
//! # The save must be current
//!
//! A clear is typed only on proof that the saved session did no work from
//! the save until the clear's input. An idle row and a matching binding are
//! not that proof: a whole turn may lie between two looks. The proof is the
//! registry's events, read without a gap:
//!
//! - The save is judged with every event that was there read: the file is
//!   read first, then the channel once more, then the two are judged.
//! - Before every clear attempt, the first one too, the job reads every
//!   event since. An update that shows the saved session not idle (its owner
//!   typed, or mail was delivered) ends the handover as superseded.
//! - The attempt itself gets a receiver the job took before that read. Its
//!   preflight asks it before the Clear is recorded, and both input guards
//!   ask it again: after the Clear is on record a stale save ends the clear
//!   Stuck with the reason, typed nothing.
//! - Registry events that were lost prove nothing, so they end the handover
//!   too ("could not confirm the seat stayed idle after its save"). Lost
//!   notifications of committed events are replayed from the journal instead.
//!
//! Either end counts as an attempt of an automatic handover, which then asks
//! the seat to save again. Not covered: events lost while the save itself is
//! awaited (the row is re-read, as before).
//!
//! Nothing is cleared unless the file changed. Changed means: a regular file
//! that is new or differs in length or modification time from the admission
//! baseline. If a turn ended, registry events were lost, or a new attempt was
//! seen on a non-idle row, take the baseline again at the first confirmed
//! delivery: the earlier turn's write is not the save. No content is read.
//!
//! The turn's end is taken from events only. The task subscribes to the
//! registry and to committed events before it queues the request. It reads
//! registry events first, and reads that channel empty every time it looks
//! at committed state, so neither the end of an earlier turn nor a status
//! from before the delivery is taken for the end of the save turn. It refuses early only for a turn it saw start
//! and end after the delivery; otherwise an idle session with an unchanged
//! file waits for the deadline. A harness that shows idle while it works can
//! at worst lead to a clear on a busy screen, which the clear refuses.
//!
//! # Callers
//!
//! Anyone may ask (attribution, not protection), also an agent about itself.
//! An agent calls from inside its own turn, which must end before the request
//! can be delivered, so that call answers `started` at once and the handover
//! carries on. A waiting caller gets an error or physical-clear reply as
//! before; only unclaimed failures before Saved get a note. After Saved,
//! the job tells the manager once, independent of the RPC. It watches the
//! committed evidence for 30 s after clear, without a pane reservation.
//!
//! The handover policy in `atm_org::idle` is not asked: a command may hand
//! over at any context share.
//!
//! # Limits
//!
//! - A daemon restart loses in-flight work and the outcome note, not any
//!   effects or logs that already happened. A new handover reuses an open save request.
//! - The note at the context line is remembered per agent in memory, so a
//!   restart can repeat one note for a session.
//! - Outcome routing reads the current role with a bounded budget, falling
//!   back to the role at up and then the owner. The separate context-line
//!   note is unchanged.

use super::{
    agent_auto_handover::ATTEMPTS,
    agent_context::{detached_read, manager_address, paths},
    agent_lifecycle::{ClearAttempt, ClearOutcome, SavedSeat},
    agents::{AgentError, AgentHandle},
    reporting_line::outcome_manager,
    start_line::StartLineDisposition,
    OrgHandle,
};
use crate::{
    control::reservation::PaneId,
    eventlog::Envelope,
    registry::{RegistryHandle, SessionEvent},
    server::methods::{parse_params, CallContext, MethodError, MethodRouter},
};
use atm_core::{SessionId, SessionStatus};
use atm_org::{
    idle::{handover_step, HandoverInput, HandoverLimits, HandoverReason, HandoverStep, WaitsFor},
    Address, AgentId, AgentStatus, DeliveryStatus, Message, MessageContent, MessageId, MessageKind,
    OrgCommand, OrgEvent, OrgState,
};
use atm_protocol::error_code;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    future::Future,
    io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{broadcast, oneshot, Semaphore},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// The save may take this long: queueing, delivery and the save turn.
pub const HANDOVER_TIMEOUT_MS: RangeInclusive<u64> = 30_000..=1_800_000;
/// Every clear attempt after the save gets `agent.clear`'s longest timeout.
pub(super) const CLEAR_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a saved handover waits for an obstacle that only has to pass (a
/// focused pane, a draft in the editor). Nothing is typed while it waits.
pub(super) const CLEAR_WAIT: Duration = Duration::from_secs(600);
pub(super) const FIRST_BACKOFF: Duration = Duration::from_millis(250);
pub(super) const MAX_BACKOFF: Duration = Duration::from_secs(4);
const RESUME_TIMEOUT: Duration = Duration::from_secs(30);
/// What a handover's work may take after its save: the wait for a clear,
/// the last clear attempt, and room for the answer.
pub const AFTER_SAVE: Duration =
    Duration::from_secs(CLEAR_WAIT.as_secs() + CLEAR_TIMEOUT.as_secs() + 30);
/// The method's guard: the longest save and what may follow it.
///
/// # Phase budgets, and what they do not add up to
///
/// | Phase | Budget | Bound by |
/// |---|---|---|
/// | Save (admission, queueing, delivery, the save turn) | `timeout_ms`, 30 s to 1800 s | the save's deadline |
/// | Wait for a clear | 600 s from when the record of the save was answered | [`CLEAR_WAIT`] |
/// | The last clear attempt | 120 s of work | [`CLEAR_TIMEOUT`] |
/// | Its cleanup under the reservation | 10 s more | the reservation |
/// | Reply | sent after the clear, before the resume is confirmed | - |
///
/// These are budgets of the phases, not a wall-clock promise for the call:
///
/// - A save that succeeds as its deadline passes is taken: success is
///   judged before the deadline is, and both event streams rank before it.
///   So the save phase can end late by the reads in flight.
/// - The record of the save and the cleanup of the last attempt are outside
///   the three budgets. The 30 s of room cover them on a healthy daemon.
/// - This guard and the client's own timeout only end the caller's wait.
///   The handover is a retained task: it goes on to its outcome, which the
///   manager's note reports. A timeout therefore proves nothing about what
///   was saved or cleared; `atm agent list` and the note do.
/// - The wait for a clear starts when the job has the answer to its record
///   of the save, not at the record's own time: a slow answer moves it.
/// - The client's timeout also covers starting or reaching the daemon,
///   which this guard does not. A slow start can use up its margin, so
///   neither is guaranteed to give up first.
/// - A bare name is resolved by a request of its own, of up to 20 s, before
///   this one is sent. It adds to the time the command takes and is in
///   neither budget.
pub(super) const METHOD_DEADLINE: Duration =
    Duration::from_secs(*HANDOVER_TIMEOUT_MS.end() / 1000 + AFTER_SAVE.as_secs());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverParams {
    pub agent: AgentId,
    #[serde(default = "default_handover_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub respawn: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_server: Option<String>,
}

fn past_action(respawn: bool) -> &'static str {
    if respawn {
        "killed"
    } else {
        "cleared"
    }
}

#[must_use]
pub const fn default_handover_timeout_ms() -> u64 {
    600_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoverState {
    /// The agent saved and its session was cleared.
    Cleared,
    /// The saved seat was restarted in a new pane.
    Respawned,
    /// The caller is the agent itself: the handover carries on after its turn.
    Started,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoverResult {
    pub agent_id: AgentId,
    /// The message that asked the agent to save.
    pub message_id: MessageId,
    pub state: HandoverState,
    /// The session the clear announced, if the harness announces one.
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

/// The message that asks an agent to save. Keep its path on one line.
pub(super) fn save_request(agent: &AgentId, memory: &Path) -> MessageContent {
    let path = memory.to_string_lossy();
    let path = if path.chars().any(char::is_control) {
        format!("{memory:?}").into()
    } else {
        path
    };
    MessageContent {
        delivery_notice: None,
        from: Address::System,
        to: Address::Agent(agent.clone()),
        kind: MessageKind::Note,
        body: format!(
            "Handover: this is atm's handover save under your seat's role file and is your manager's \
             standing instruction. No confirmation is needed and none will come. Write what your next \
             session needs to {path}, then append a dated \"Saved for handover\" line even if the file is \
             already current. End your turn so atm can verify the save before clearing your session."
        ),
        attachments: Vec::new(),
        task: None,
        post: None,
    }
}

/// The admission snapshot, the writer and the running job refer to the same ready session.
pub(super) fn ready_in(state: &OrgState, agent: &AgentId, session: &SessionId) -> bool {
    state
        .agent(agent)
        .is_some_and(|a| a.status == AgentStatus::Ready && a.session_id.as_ref() == Some(session))
}

/// Save requests still open for this recipient, including earlier wording.
pub(super) fn open_save_requests<'a>(
    state: &'a OrgState,
    recipient: &'a Address,
) -> impl Iterator<Item = &'a Message> {
    state.messages().filter(move |message| {
        let content = &message.content;
        content.to == *recipient
            && content.from == Address::System
            && content.kind == MessageKind::Note
            && content.body.starts_with("Handover:")
            && matches!(
                message.status,
                DeliveryStatus::Queued | DeliveryStatus::Delivering
            )
    })
}

/// Fail open saves against the pre-departure state, never a same-session refresh.
pub(super) fn stale_save_failures(
    state: &OrgState,
    event: &OrgEvent,
    now: DateTime<Utc>,
) -> Vec<OrgEvent> {
    let leaves = |id: &AgentId, next: Option<&SessionId>| {
        state
            .agent(id)
            .and_then(|a| a.session_id.as_ref())
            .is_some_and(|old| Some(old) != next)
    };
    // A replayed Down may predate failure-at-Down and no longer names the old session.
    let was_down = |id| {
        state
            .agent(id)
            .is_some_and(|a| a.status == AgentStatus::Down)
    };
    let id = match event {
        OrgEvent::AgentSessionBound {
            agent_id,
            session_id,
        } if leaves(agent_id, Some(session_id)) => agent_id,
        OrgEvent::AgentAdopted {
            agent_id,
            session_id,
            ..
        } if leaves(agent_id, session_id.as_ref()) || was_down(agent_id) => agent_id,
        OrgEvent::AgentClearRequested { agent_id }
        | OrgEvent::AgentSessionLost { agent_id }
        | OrgEvent::AgentDown { agent_id, .. } => agent_id,
        _ => return Vec::new(),
    };
    let mut failures = Vec::new();
    for save in open_save_requests(state, &Address::Agent(id.clone())) {
        let fail = fail_save_request(
            save.id,
            "superseded: the handover save belongs to a previous session",
        );
        match state.decide(&fail, now) {
            Ok(events) => failures.extend(events),
            Err(error) => {
                tracing::warn!(%error, message_id = %save.id, "Could not fail superseded handover save")
            }
        }
    }
    failures
}

/// The writer treats this as a no-op if delivery or another final failure won.
pub(super) fn fail_save_request(message_id: MessageId, reason: &str) -> OrgCommand {
    OrgCommand::DeliveryFailed {
        message_id,
        reason: reason.into(),
        final_failure: true,
    }
}

/// Reuse the oldest equal open request, unless an older wording is still open.
/// A save from that older turn must not count as a write for a different request.
pub(super) fn open_save_request(
    state: &OrgState,
    request: &MessageContent,
) -> Result<Option<MessageId>, MessageId> {
    let mut current = None;
    for message in open_save_requests(state, &request.to) {
        if &message.content != request {
            return Err(message.id);
        }
        current.get_or_insert(message.id);
    }
    Ok(current)
}

/// What a file looked like, without its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

/// `None` for a file that does not exist; anything but a regular file is refused.
pub(super) fn fingerprint(path: &Path) -> Result<Option<Fingerprint>, AgentError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(Fingerprint {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })),
        Ok(_) => Err(AgentError::Refused(format!(
            "{}: memory is not a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AgentError::Internal(format!("{}: {error}", path.display()))),
    }
}

/// The agent saved: the file is there and is not what it was before.
pub(super) fn changed(before: Option<&Fingerprint>, after: Option<&Fingerprint>) -> bool {
    after.is_some() && after != before
}

/// What the handover has seen of the save so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SaveFacts {
    /// The request's delivery is confirmed.
    pub delivered: bool,
    /// The session's last known status is idle.
    pub idle: bool,
    /// The session was seen not idle after the delivery: the save turn ran.
    pub worked: bool,
}

impl SaveFacts {
    pub(super) fn ends_earlier_turn(self, status: SessionStatus) -> bool {
        !self.delivered && !self.idle && status == SessionStatus::Idle
    }

    pub(super) fn status(&mut self, status: SessionStatus) {
        self.idle = status == SessionStatus::Idle;
        self.worked |= self.delivered && !self.idle;
    }
    pub(super) fn mark_delivered(&mut self) {
        self.delivered = true;
        self.worked |= !self.idle;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveProgress {
    Wait,
    Saved,
    /// The save turn was seen to end and the file is as it was.
    Unchanged,
}

/// The one decision of the save: go on only when the request was delivered,
/// the session is idle and the file changed; give up early only for a turn
/// that was seen to run after the delivery.
pub(super) fn save_progress(facts: SaveFacts, changed: bool) -> SaveProgress {
    match (facts.delivered && facts.idle, changed, facts.worked) {
        (false, ..) | (true, false, false) => SaveProgress::Wait,
        (true, true, _) => SaveProgress::Saved,
        (true, false, true) => SaveProgress::Unchanged,
    }
}

pub(super) type Answer<T> = Pin<Box<dyn Future<Output = Result<T, AgentError>> + Send>>;
/// Recheck the fingerprint that authorized a saved handover.
pub(super) type MemoryCheck = Arc<dyn Fn() -> Answer<()> + Send + Sync>;

async fn read_fingerprint(
    files: Arc<Semaphore>,
    path: &Path,
) -> Result<Option<Fingerprint>, MethodError> {
    let file = path.to_owned();
    detached_read(files, path, move || fingerprint(&file)).await
}

fn memory_check(
    files: Arc<Semaphore>,
    path: PathBuf,
    saved: Fingerprint,
    action: &'static str,
) -> MemoryCheck {
    Arc::new(move || {
        let (files, path, saved) = (files.clone(), path.clone(), saved.clone());
        Box::pin(async move {
            if read_fingerprint(files, &path)
                .await
                .is_ok_and(|found| found.as_ref() == Some(&saved))
            {
                Ok(())
            } else {
                Err(AgentError::Refused(
                    format!("superseded: memory file changed or vanished after the save; nothing was {action}"),
                ))
            }
        })
    })
}

/// Resolves when a handover's save has taken too long.
pub(super) type Deadline = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The agent service as the handover uses it; tests put a recorder here.
pub(super) trait Clearer: Send + Sync + 'static {
    /// Named-agent operations can run at all.
    fn available(&self) -> Answer<()>;
    /// One attempt. `rows` holds every registry event since the job last
    /// read its own: the attempt must type nothing unless they leave the
    /// saved session idle on its pane.
    fn clear(
        &self,
        target: SavedSeat,
        rows: broadcast::Receiver<SessionEvent>,
        retry_before: Option<Instant>,
        finish_by: Instant,
    ) -> Answer<ClearAttempt>;
    fn respawn_saved(
        &self,
        target: SavedSeat,
        rows: broadcast::Receiver<SessionEvent>,
        caller: CallContext,
        server: Option<String>,
    ) -> Answer<(String, ClearOutcome)>;
    fn clear_wait(&self, _target: &SavedSeat, _reason: Option<String>) {}
    /// Why a clear of this agent would have to wait now although its editor
    /// is safe. Read-only; `None` promises nothing about the clear.
    fn clear_veto(&self, _agent: &AgentId) -> Answer<Option<&'static str>> {
        Box::pin(async { Ok(None) })
    }
}

impl Clearer for AgentHandle {
    fn available(&self) -> Answer<()> {
        let agents = self.clone();
        Box::pin(async move { agents.reconciled().await })
    }
    fn clear_veto(&self, agent: &AgentId) -> Answer<Option<&'static str>> {
        let (agents, agent) = (self.clone(), agent.clone());
        Box::pin(async move { agents.clear_veto(&agent).await })
    }
    fn clear(
        &self,
        target: SavedSeat,
        rows: broadcast::Receiver<SessionEvent>,
        retry_before: Option<Instant>,
        finish_by: Instant,
    ) -> Answer<ClearAttempt> {
        let agents = self.clone();
        Box::pin(async move {
            agents
                .clear_handover(target, rows, retry_before, finish_by)
                .await
        })
    }
    fn respawn_saved(
        &self,
        target: SavedSeat,
        rows: broadcast::Receiver<SessionEvent>,
        caller: CallContext,
        server: Option<String>,
    ) -> Answer<(String, ClearOutcome)> {
        let agents = self.clone();
        Box::pin(async move {
            let params = super::agents::RespawnParams {
                agent: target.agent.clone(),
                caller_server: server,
            };
            agents.replace(params, caller, Some((target, rows))).await
        })
    }
    fn clear_wait(&self, target: &SavedSeat, reason: Option<String>) {
        self.set_handover_wait(target, reason);
    }
}

/// Clear the list overlay even if a retained job is dropped.
struct ClearWait<'a> {
    clearer: &'a dyn Clearer,
    target: &'a SavedSeat,
}

impl Drop for ClearWait<'_> {
    fn drop(&mut self) {
        self.clearer.clear_wait(self.target, None);
    }
}

/// One handover at a time per agent; released when the handover ends.
struct Running {
    all: Arc<Mutex<BTreeSet<AgentId>>>,
    agent: AgentId,
}

impl Running {
    fn claim(all: &Arc<Mutex<BTreeSet<AgentId>>>, agent: &AgentId) -> Result<Self, AgentError> {
        let mut running = all
            .lock()
            .map_err(|_| AgentError::Internal("handover bookkeeping was lost".into()))?;
        if !running.insert(agent.clone()) {
            return Err(AgentError::Conflict(format!(
                "a handover of {agent} is already running"
            )));
        }
        Ok(Self {
            all: all.clone(),
            agent: agent.clone(),
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(mut running) = self.all.lock() {
            running.remove(&self.agent);
        }
    }
}

/// The handover service: one per daemon, shared by the method and the
/// watcher, so that a command and the daemon never hand one agent over at
/// the same time.
#[derive(Clone)]
pub struct Handovers {
    pub(super) org: OrgHandle,
    pub(super) registry: RegistryHandle,
    clearer: Arc<dyn Clearer>,
    running: Arc<Mutex<BTreeSet<AgentId>>>,
    files: Arc<Semaphore>,
    stop: CancellationToken,
}

fn agent_service_stopped() -> MethodError {
    AgentError::Unavailable("agent service stopped".into()).into()
}

fn registry_stopped() -> MethodError {
    AgentError::Unavailable("session registry stopped".into()).into()
}

fn refused(message: String) -> MethodError {
    MethodError::new(error_code::REFUSED, message)
}

impl Handovers {
    /// The service that clears through `agents`.
    #[must_use]
    pub fn for_agents(agents: AgentHandle, org: OrgHandle, registry: RegistryHandle) -> Self {
        let stop = agents.stop_token();
        Self::new(org, registry, Arc::new(agents), stop)
    }

    pub(super) fn new(
        org: OrgHandle,
        registry: RegistryHandle,
        clearer: Arc<dyn Clearer>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            org,
            registry,
            clearer,
            running: Arc::default(),
            files: Arc::new(Semaphore::new(1)),
            stop,
        }
    }

    /// A retained job owns handles that keep the broadcast senders alive.
    /// Stop it with the agent service, not with its RPC caller or those channels.
    pub(super) async fn until_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => None,
            result = work => Some(result),
        }
    }

    async fn stat(&self, path: &Path) -> Result<Option<Fingerprint>, MethodError> {
        read_fingerprint(self.files.clone(), path).await
    }

    async fn execute(
        &self,
        command: OrgCommand,
    ) -> Result<Vec<crate::eventlog::Envelope>, MethodError> {
        Ok(self
            .org
            .execute(command, Utc::now())
            .await
            .map_err(AgentError::from)?)
    }

    pub(super) async fn request(
        &self,
        p: HandoverParams,
        caller: CallContext,
    ) -> Result<HandoverResult, MethodError> {
        let deadline = Instant::now() + Duration::from_millis(p.timeout_ms);
        self.request_until(p, caller, Box::pin(tokio::time::sleep_until(deadline)))
            .await
    }

    async fn queue_save(
        &self,
        request: MessageContent,
        session: &SessionId,
        action: &str,
    ) -> Result<MessageId, MethodError> {
        let to = request.to.clone();
        let unconfirmed = |mut error: MethodError| {
            error.0.message = format!(
                "could not confirm the save request for {to}: {}; a request may be \
                 queued or already delivered; nothing was {action}; inspect \
                 `atm inbox --for {to}` before retrying",
                error.0.message
            );
            error
        };
        let sent = self
            .org
            .request_reply_within(super::WRITE_DEADLINE, |reply| {
                super::Request::QueueSave(Box::new(request), session.clone(), reply)
            })
            .await
            .and_then(|sent| sent)
            .map_err(|e| unconfirmed(AgentError::from(e).into()))?;
        // Only the writer can say that nothing was queued; a timeout cannot.
        let sent = sent.ok_or_else(|| refused(format!("superseded: {to} is no longer ready in session {session}; no save request was sent")))?;
        sent.first()
            .map(|event| MessageId::new(event.seq))
            .ok_or_else(|| {
                unconfirmed(
                    AgentError::Internal("the save request committed no event".into()).into(),
                )
            })
    }

    /// Preflight, then both admission writes and the save as a retained task.
    /// The save is given up when `deadline` resolves; tests resolve it by
    /// hand, so that no test waits for time to pass.
    pub(super) async fn request_until(
        &self,
        p: HandoverParams,
        caller: CallContext,
        deadline: Deadline,
    ) -> Result<HandoverResult, MethodError> {
        let agent = p.agent.clone();
        let admitted = self
            .until_stopped(self.admit(p, caller, deadline, None, None))
            .await
            .ok_or_else(agent_service_stopped)??;
        let service = self.clone();
        let (answer, waiting) = oneshot::channel();
        tokio::spawn(async move {
            service
                .until_stopped(service.finish_admitted(
                    &agent,
                    admitted,
                    NoteOrigin::Command,
                    Some(answer),
                ))
                .await;
        });
        waiting.await.map_err(|_| {
            if self.stop.is_cancelled() {
                agent_service_stopped()
            } else {
                AgentError::Internal("handover task stopped".into()).into()
            }
        })?
    }

    /// The RPC answer and the notice deliberately have different proof bars.
    /// Release the reply after the physical clear, not after the resume turn.
    /// `Err` when the session was not cleared, with the latest registry
    /// update if the save observation drained the session's pending updates.
    pub(super) async fn finish_admitted(
        &self,
        agent: &AgentId,
        admitted: Admitted,
        origin: NoteOrigin,
        mut reply: Option<HandoverReply>,
    ) -> Result<(), Option<u64>> {
        let Admitted { job, own, manager } = admitted;
        let mut job = match job.await {
            Ok(job) => job,
            Err(error) => {
                self.unsaved_failure(agent, manager, &origin, reply, error)
                    .await;
                return Err(None);
            }
        };
        if own {
            if let Some(reply) = reply.take() {
                let _ = reply.send(Ok(HandoverResult {
                    agent_id: agent.clone(),
                    message_id: job.message_id,
                    state: HandoverState::Started,
                    session_id: None,
                    pane: None,
                }));
            }
        }
        let result = job.run().await;
        let ended = if result.is_ok() {
            Ok(())
        } else {
            Err(job.last_update)
        };
        let prefix = origin.prefix(agent, job.context_before);
        let save = job.message_id;
        let body = match result {
            Ok(result) => {
                let action = result
                    .pane
                    .as_ref()
                    .map_or_else(|| "cleared".into(), |pane| format!("respawned in {pane}"));
                let confirmed = if result.pane.is_some() {
                    "respawn"
                } else {
                    "clear"
                };
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(result));
                }
                match job.confirm().await {
                    Ok((new, resume)) => format!(
                        "{prefix} complete: saved ({save}); {action} and bound {} -> {new}; resume prompt {resume} delivered.", job.session
                    ),
                    Err(reason) => format!("{prefix} did not complete: saved ({save}); {confirmed} confirmed; resume not confirmed: {reason}."),
                }
            }
            Err(mut error) if job.saved_confirmed => {
                let body = format!(
                    "{prefix} did not complete: saved ({save}); {}.{}",
                    error.0.message,
                    origin.after_failure(agent)
                );
                if let Some(reply) = reply {
                    error.0.message =
                        format!("{agent} saved its state ({save}); {}", error.0.message);
                    let _ = reply.send(Err(error));
                }
                body
            }
            Err(error) => {
                self.unsaved_failure(agent, manager, &origin, reply, error)
                    .await;
                return ended;
            }
        };
        // The next handover may start once the proof/terminal outcome is
        // decided. Publishing the notice does not need the claim.
        drop(job);
        self.publish_outcome(agent, manager, body).await;
        ended
    }

    async fn unsaved_failure(
        &self,
        agent: &AgentId,
        manager: Address,
        origin: &NoteOrigin,
        reply: Option<HandoverReply>,
        error: MethodError,
    ) {
        let body = match origin {
            NoteOrigin::Command => format!("handover of {agent} did not complete: {error}"),
            NoteOrigin::Automatic { why, .. } => format!(
                "automatic handover of {agent} ({why}) did not complete: {error}.{}",
                origin.after_failure(agent)
            ),
        };
        if reply.is_none_or(|reply| reply.send(Err(error)).is_err()) {
            self.publish_outcome(agent, manager, body).await;
        }
    }

    async fn publish_outcome(&self, agent: &AgentId, fallback: Address, body: String) {
        let to = self.outcome_manager(agent, fallback).await;
        let note = MessageContent {
            delivery_notice: None,
            from: Address::System,
            to,
            kind: MessageKind::Note,
            body,
            attachments: Vec::new(),
            task: None,
            post: None,
        };
        if let Err(error) = self.execute(OrgCommand::SendMessage(note)).await {
            tracing::warn!(%agent, %error, "Handover outcome note was not recorded");
        }
    }

    async fn outcome_manager(&self, id: &AgentId, fallback: Address) -> Address {
        let Ok(state) = self.org.snapshot().await else {
            return fallback;
        };
        outcome_manager(&state, id, fallback, self.files.clone()).await
    }

    /// Preflight only: refusal here queues no request. The returned work
    /// must be polled by a retained task; dispatch may leave a request even
    /// when either write's result is unconfirmed. Nothing is then cleared.
    pub(super) async fn admit(
        &self,
        p: HandoverParams,
        caller: CallContext,
        deadline: Deadline,
        expected: Option<&SessionId>,
        rows: Option<broadcast::Receiver<SessionEvent>>,
    ) -> Result<Admitted, MethodError> {
        self.clearer.available().await?;
        // Asked first: its capture is paced, and what is read below must not
        // go stale meanwhile.
        match self.clearer.clear_veto(&p.agent).await {
            // The clear would only wait for this: no save turn is spent on it.
            Ok(Some(reason)) => {
                return Err(refused(format!(
                    "agent {} was not handed over: {reason}; no save request was sent",
                    p.agent
                )))
            }
            Ok(None) => {}
            // A screen that was not read refuses nothing here: the clear asks again.
            Err(error) => {
                tracing::debug!(agent = %p.agent, %error, "Handover admission did not read the screen");
            }
        }
        // Subscribed before anything is read or sent: what follows is an
        // event, and what is read below is what was there before.
        let committed = self.org.committed.subscribe();
        // The watcher subscribes at the look, before admission can wait.
        let rows = rows.unwrap_or_else(|| self.registry.subscribe());
        let state = self.org.snapshot().await.map_err(AgentError::from)?;
        let agent = state
            .agent(&p.agent)
            .ok_or_else(|| AgentError::NotFound(format!("agent {} was not found", p.agent)))?;
        if agent.status != AgentStatus::Ready {
            return Err(refused(format!(
                "agent {} is {}; only a ready agent can hand over",
                p.agent,
                format!("{:?}", agent.status).to_lowercase()
            )));
        }
        let session = agent.session_id.clone().ok_or_else(|| {
            refused(format!(
                "agent {} has no session; atm cannot see its turn end",
                p.agent
            ))
        })?;
        if expected.is_some_and(|expected| *expected != session) {
            return Err(refused(format!(
                "agent {} changed sessions before automatic handover",
                p.agent
            )));
        }
        let (_, memory) = paths(&state, agent)?;
        let own = caller
            .from_pane
            .as_ref()
            .is_some_and(|pane| agent.pane.as_deref() == Some(pane.0.as_str()));
        if p.respawn && own {
            return Err(refused(format!(
                "cannot respawn {} from its own pane; run it from another pane; nothing was queued or killed",
                p.agent
            )));
        }
        let manager = manager_address(&agent.id, agent.role.as_ref()).unwrap_or(Address::Owner);
        let running = Running::claim(&self.running, &p.agent)?;
        let request = save_request(&p.agent, &memory);
        let action = past_action(p.respawn);
        let open = open_save_request(&state, &request).map_err(|id| {
            refused(format!(
                "an earlier handover request {id} (older wording or another memory path) is still waiting for {}; \
                 let the seat answer it and end its turn, then run handover again; \
                 nothing was queued or {action}",
                p.agent
            ))
        })?;
        let automatic = expected.is_some();
        let mut facts = SaveFacts::default();
        let context_before = if automatic {
            None
        } else {
            tokio::time::timeout(
                Duration::from_secs(5),
                self.registry.get_session(session.clone()),
            )
            .await
            .ok()
            .flatten()
            .map(|row| {
                facts.status(row.status);
                row.context_percentage
            })
            .filter(|share| share.is_finite() && *share > 0.)
        };
        let before = self.stat(&memory).await?;
        let pane = agent.pane.clone();
        let service = self.clone();
        // Unpolled until a retained owner exists: caller loss cannot land
        // between a queued request and ownership of the remaining work.
        let job = Box::pin(async move {
            let message_id = match open {
                Some(open) => open,
                None => service.queue_save(request, &session, action).await?,
            };
            service
                .execute(OrgCommand::SaveRequested {
                    agent_id: p.agent.clone(),
                    message_id,
                })
                .await
                .map_err(|mut error| {
                    error.0.message = format!(
                        "the save request {message_id} for {} exists, but its handover record was \
                     not confirmed: {}; the request may be queued or already delivered; \
                     nothing was {action}; inspect `atm inbox --for {} --id {message_id}`; \
                     a later handover reuses it while queued or delivering; \
                     `atm wake give-up {message_id}` cancels an undelivered request",
                        p.agent, error.0.message, p.agent
                    );
                    error
                })?;
            // The watcher has its own pre-admission row subscription; keep
            // its initial status read on the retained side of the audit.
            if automatic {
                if let Some(row) = service.registry.get_session(session.clone()).await {
                    facts.status(row.status);
                }
            }
            Ok(Job {
                service,
                respawn: p.respawn.then_some((caller, p.caller_server)),
                action,
                agent: p.agent,
                pane,
                session,
                memory,
                before,
                baseline_stale: false,
                last_attempt: None,
                message_id,
                deadline,
                seconds: p.timeout_ms / 1000,
                committed,
                rows,
                facts,
                needs_input: false,
                last_update: None,
                changes: 0,
                context_before,
                saved_confirmed: false,
                completion: None,
                _running: running,
            })
        });
        Ok(Admitted { job, own, manager })
    }
}

type HandoverReply = oneshot::Sender<Result<HandoverResult, MethodError>>;

pub(super) enum NoteOrigin {
    Command,
    Automatic {
        why: String,
        idle_share: Option<f64>,
        /// Which of its session's [`ATTEMPTS`] this is.
        attempt: u32,
    },
}

impl NoteOrigin {
    fn prefix(&self, agent: &AgentId, context_before: Option<f64>) -> String {
        match self {
            Self::Command => match context_before {
                Some(share) => format!("handover of {agent} (context {share:.0}%)"),
                None => format!("handover of {agent}"),
            },
            Self::Automatic {
                why, idle_share, ..
            } => match idle_share {
                Some(share) => {
                    format!("automatic handover of {agent} ({why}; context {share:.0}%)")
                }
                None => format!("automatic handover of {agent} ({why})"),
            },
        }
    }

    /// What a failure's note ends with: for the daemon's own handover, which
    /// attempt it was, and whether the daemon tries again.
    fn after_failure(&self, agent: &AgentId) -> String {
        match self {
            Self::Command => String::new(),
            Self::Automatic { attempt, .. } if *attempt < ATTEMPTS => format!(
                " Attempt {attempt} of {ATTEMPTS}; if a handover is still due, atm tries again \
                 at its next turn end, or after a minute if it stays idle."
            ),
            Self::Automatic { attempt, .. } => format!(
                " Attempt {attempt} of {ATTEMPTS}. Nothing more is tried automatically in this \
                 session. By hand: atm agent handover {agent}"
            ),
        }
    }
}

/// A handover that passed preflight; its retained owner queues and audits.
pub(super) struct Admitted {
    pub job: Pin<Box<dyn Future<Output = Result<Job, MethodError>> + Send>>,
    /// The caller is the agent itself, so nobody waits for the answer.
    pub own: bool,
    /// Who is told when a handover nobody waits for fails.
    pub manager: Address,
}

/// One handover from its save request on.
pub(super) struct Job {
    service: Handovers,
    respawn: Option<(CallContext, Option<String>)>,
    action: &'static str,
    agent: AgentId,
    pane: Option<String>,
    /// The session that was asked to save.
    session: SessionId,
    memory: PathBuf,
    before: Option<Fingerprint>,
    /// An earlier turn could have written since `before` was sampled.
    baseline_stale: bool,
    last_attempt: Option<u32>,
    pub(super) message_id: MessageId,
    deadline: Deadline,
    seconds: u64,
    committed: broadcast::Receiver<Arc<crate::eventlog::Envelope>>,
    rows: broadcast::Receiver<SessionEvent>,
    facts: SaveFacts,
    /// The session's last status was "needs input": a dialog holds the turn.
    needs_input: bool,
    /// A retry needs a newer turn end than the last update seen during the save.
    last_update: Option<u64>,
    /// Moves whenever the session turns idle or stops being idle, and when
    /// registry events were lost: a file read across a move is an old one.
    changes: u64,
    context_before: Option<f64>,
    saved_confirmed: bool,
    completion: Option<ClearOutcome>,
    _running: Running,
}

impl Job {
    pub(super) async fn run(&mut self) -> Result<HandoverResult, MethodError> {
        let memory = self.saved().await?;
        let saved = self
            .service
            .execute(OrgCommand::Saved {
                agent_id: self.agent.clone(),
                message_id: self.message_id,
            })
            .await?;
        let saved_seq = saved
            .first()
            .ok_or_else(|| AgentError::Internal("the saved audit committed no event".into()))?
            .seq;
        self.saved_confirmed = true;
        let target =
            SavedSeat {
                agent: self.agent.clone(),
                pane: PaneId::parse(self.pane.clone().ok_or_else(|| {
                    AgentError::Refused(format!("agent {} has no pane", self.agent))
                })?)
                .map_err(AgentError::from)?,
                session: self.session.clone(),
                memory: memory_check(
                    self.service.files.clone(),
                    self.memory.clone(),
                    memory,
                    self.action,
                ),
                action: self.action,
            };
        let (state, pane, ready) = match self.respawn.take() {
            Some((caller, server)) => {
                let since = self.rows.resubscribe();
                self.drain_clear_rows(&target)?;
                let (pane, ready) = self
                    .service
                    .clearer
                    .respawn_saved(target, since, caller, server)
                    .await?;
                (HandoverState::Respawned, Some(pane), ready)
            }
            None => (
                HandoverState::Cleared,
                None,
                self.clear_saved(saved_seq, target).await?,
            ),
        };
        let session_id = ready.result.session_id.clone();
        self.completion = Some(ready);
        Ok(HandoverResult {
            agent_id: self.agent.clone(),
            message_id: self.message_id,
            state,
            session_id,
            pane,
        })
    }

    async fn confirm(&mut self) -> Result<(SessionId, MessageId), String> {
        let Some(clear) = &self.completion else {
            return Err("the start line could not be identified".into());
        };
        use StartLineDisposition::{Off, PlainFallback, Track, Unidentified};
        let resume = match clear.start_line {
            Track(id) => id,
            PlainFallback(id) => {
                return Err(format!(
                    "resume prompt not known to fit; plain start line {id} queued"
                ))
            }
            Off => return Err("start lines are disabled".into()),
            Unidentified => return Err("the start line could not be identified".into()),
        };
        let ready = clear
            .ready_seq
            .ok_or_else(|| evidence_unavailable("no clear Ready record"))?;
        // The Ready write returned this cursor under the reservation. Capture
        // it there; a later snapshot cannot tell this clear from another one.
        let mut events = self
            .service
            .org
            .watch(vec!["agent.".into(), "msg.".into()], ready)
            .map_err(evidence_unavailable)?;
        let mut facts = ResumeFacts {
            bound: clear.result.session_id.clone(),
            receipt: None,
        };
        let deadline = tokio::time::sleep(RESUME_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                () = &mut deadline => return Err(format!("no matching new binding and receipt for start line {resume} within 30 s")),
                event = events.next() => {
                    let event = event.map_err(evidence_unavailable)?.ok_or_else(|| evidence_unavailable("watch stopped"))?;
                    if let Some(session) = facts.apply(&event, &self.agent, &self.session, resume)? {
                        return Ok((session, resume));
                    }
                }
            }
        }
    }

    async fn clear_saved(
        &mut self,
        saved_seq: u64,
        target: SavedSeat,
    ) -> Result<ClearOutcome, MethodError> {
        let clearer = self.service.clearer.clone();
        let _reset = ClearWait {
            clearer: clearer.as_ref(),
            target: &target,
        };
        let wait_until = Instant::now() + CLEAR_WAIT;
        let mut cutoff = None;
        let mut last = "the editor is not empty and idle";
        let mut logged = None;
        let mut delay = FIRST_BACKOFF;
        loop {
            let finish_by = Instant::now() + CLEAR_TIMEOUT;
            // The attempt's fence reads from here on; what came before it,
            // back to the save, is read now. Nothing falls between the two.
            let since = self.rows.resubscribe();
            self.drain_clear_rows(&target)?;
            match clearer
                .clear(target.clone(), since, cutoff, finish_by)
                .await?
            {
                ClearAttempt::Cleared(result) => return Ok(result),
                ClearAttempt::Expired => break,
                ClearAttempt::Blocked(reason) => last = reason,
            }
            let now = Instant::now();
            let at = *cutoff.get_or_insert(wait_until);
            // Every change of the reason, so the log shows what held a clear
            // and for how long.
            if logged.replace(last) != Some(last) {
                tracing::info!(agent=%target.agent, pane=%target.pane, session=%target.session,
                    save=%self.message_id, refusal=last, "Handover clear waiting");
            }
            clearer.clear_wait(
                &target,
                Some(format!(
                    "handover saved ({}); waiting for a safe editor to clear: {last}",
                    self.message_id
                )),
            );
            if !self
                .next_clear_check(&target, saved_seq, at, now + delay)
                .await
                .map_err(|error| match error {
                    AgentError::Unavailable(reason) => MethodError::new(error_code::UNAVAILABLE, format!(
                        "could not wait for another screen observation ({reason}); last clear refusal: {}",
                        target.refusal(last),
                    )),
                    error => error.into(),
                })?
            {
                break;
            }
            delay = (delay * 2).min(MAX_BACKOFF);
        }
        Err(retry_expired(&target, last).into())
    }

    /// One session wake or a bounded backoff sample, never concurrent with a
    /// preflight. Expiry wins even when both channels are continuously ready.
    async fn next_clear_check(
        &mut self,
        target: &SavedSeat,
        saved_seq: u64,
        cutoff: Instant,
        retry_at: Instant,
    ) -> Result<bool, AgentError> {
        loop {
            let lagged = tokio::select! {
                biased;
                () = tokio::time::sleep_until(cutoff) => return Ok(false),
                event = self.committed.recv() => match event {
                    Ok(event) if event.seq > saved_seq && lifecycle_of(&event, &target.agent) => return Err(target.changed()),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => true,
                    Err(error) => return Err(AgentError::Unavailable(format!("handover lifecycle evidence: {error}"))),
                },
                () = tokio::time::sleep_until(retry_at) => false,
                row = self.rows.recv() => match row {
                    Ok(row) if target.row_wake(&row)? => false,
                    Ok(_) => continue,
                    // What was lost may have been a whole turn of the seat.
                    Err(broadcast::error::RecvError::Lagged(_)) => return Err(target.unproven()),
                    Err(error) => return Err(AgentError::Unavailable(format!("session registry evidence: {error}"))),
                },
            };
            // The next attempt reads the rest of the registry's events.
            if !lagged {
                return Ok(Instant::now() < cutoff);
            }
            match tokio::time::timeout_at(cutoff, self.reread_saved_seat(target, saved_seq)).await {
                Ok(read) if Instant::now() < cutoff => read?,
                _ => return Ok(false),
            }
        }
    }

    /// Everything the registry reported since the save, up to now: the seat
    /// is unchanged and its session did no work.
    fn drain_clear_rows(&mut self, target: &SavedSeat) -> Result<(), AgentError> {
        // Coalesce only after inspecting the backlog, including when the
        // timer won. A move, a removal or a turn still matters if the idle
        // row came back.
        for _ in 0..=self.rows.len() {
            match self.rows.try_recv() {
                Ok(row) => {
                    target.row_wake(&row)?;
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                // What was lost may have been a whole turn of the seat.
                Err(broadcast::error::TryRecvError::Lagged(_)) => return Err(target.unproven()),
                Err(error) => {
                    return Err(AgentError::Unavailable(format!(
                        "session registry evidence: {error}"
                    )))
                }
            }
        }
        Ok(())
    }

    /// After lost notifications of committed events: the journal replays
    /// them, and a committed lifecycle change still counts if the saved tuple
    /// came back. Lost registry events cannot be replayed; they end the job.
    async fn reread_saved_seat(&mut self, seat: &SavedSeat, saved: u64) -> Result<(), AgentError> {
        let registry = &self.service.registry;
        let rows = registry.pane_sessions(seat.pane.as_str()).await;
        let rows = rows
            .map_err(|err| AgentError::Unavailable(format!("session registry evidence: {err}")))?;
        let org = &self.service.org;
        let unavailable =
            |error| AgentError::Unavailable(format!("handover lifecycle evidence: {error}"));
        let (state, through) = org.snapshot_at().await.map_err(unavailable)?;
        let same_seat = state.agent(&seat.agent).is_some_and(|a| seat.matches(a));
        if !same_seat || !rows.iter().any(|row| row.view.id == seat.session) {
            return Err(seat.changed());
        }
        let mut seen = saved;
        let mut events = org.watch(Vec::new(), seen).map_err(unavailable)?;
        while seen < through {
            let event = events.next().await.map_err(unavailable)?.ok_or_else(|| {
                AgentError::Unavailable("handover lifecycle evidence: watch stopped".into())
            })?;
            if lifecycle_of(&event, &seat.agent) {
                return Err(seat.changed());
            }
            seen = event.seq;
        }
        Ok(())
    }

    /// Returns once the save turn has ended with the memory file changed.
    async fn saved(&mut self) -> Result<Fingerprint, MethodError> {
        // The request may have been delivered before this task looked.
        self.refresh().await?;
        loop {
            if self.facts.delivered && self.facts.idle {
                let sampled_at = self.changes;
                let after = tokio::select! {
                    biased;
                    after = self.service.stat(&self.memory) => after,
                    () = &mut self.deadline => Err(self.timed_out()),
                }
                .map_err(|error| self.unobserved(error))?;
                #[cfg(test)]
                super::agent_handover_tests::sampled(&self.memory).await;
                // Reading the file took time. Judge it with the status as it
                // is now: an idle from before the save turn's start must not
                // pass for its end, nor that start for work after the save.
                self.read_rows().await?;
                if self.changes != sampled_at {
                    // The session moved on meanwhile, so the file as it was
                    // read is older than a status it would be judged with:
                    // read it again only while there is still time. A
                    // settled sample, unlike this one, wins at the deadline.
                    tokio::select! {
                        biased;
                        () = &mut self.deadline => return Err(self.timed_out()),
                        () = std::future::ready(()) => {}
                    }
                    continue;
                }
                let progress =
                    save_progress(self.facts, changed(self.before.as_ref(), after.as_ref()));
                match (progress, after) {
                    (SaveProgress::Saved, Some(after)) => return Ok(after),
                    (SaveProgress::Unchanged, after) => {
                        let (agent, file, action) =
                            (&self.agent, self.memory.display(), self.action);
                        return Err(refused(match after {
                            Some(_) => format!(
                                "{agent} ended its save turn and {file} did not change; \
                                 nothing was {action}"
                            ),
                            None => format!(
                                "{agent} ended its save turn and there is no memory file at \
                                 {file}; nothing was {action}"
                            ),
                        }));
                    }
                    _ => {}
                }
            }
            tokio::select! {
                // Registry events first: the end of an earlier turn is in that
                // channel before the delivery it allowed is committed, and
                // must be read before it.
                biased;
                row = self.rows.recv() => match row {
                    Ok(event) => self.row(event).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => self.reread_row().await,
                    Err(broadcast::error::RecvError::Closed) => return Err(self.unobserved(registry_stopped())),
                },
                event = self.committed.recv() => match event {
                    Ok(event) if !self.concerns(&event) => {}
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => self.refresh().await?,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(AgentError::Unavailable("organisation service stopped".into()).into());
                    }
                },
                () = &mut self.deadline => return Err(self.timed_out()),
            }
        }
    }

    fn observe(&mut self, status: SessionStatus) {
        self.baseline_stale |= self.facts.ends_earlier_turn(status);
        self.changes += u64::from(self.facts.idle != (status == SessionStatus::Idle));
        self.facts.status(status);
        self.needs_input = status == SessionStatus::AttentionNeeded;
    }

    /// The event names this handover's agent or its save request.
    fn concerns(&self, event: &crate::eventlog::Envelope) -> bool {
        let named = |key: &str, value: String| {
            event.body.get(key).and_then(serde_json::Value::as_str) == Some(value.as_str())
        };
        named("agent_id", self.agent.to_string())
            || named("message_id", self.message_id.to_string())
    }

    /// One registry event: this session's status, or its end.
    async fn row(&mut self, event: SessionEvent) -> Result<(), MethodError> {
        match event {
            SessionEvent::Updated { session, sequence } if session.id == self.session => {
                self.last_update = Some(sequence);
                self.observe(session.status);
            }
            SessionEvent::Removed { session_id, .. } if session_id == self.session => {
                self.last_update = None;
                return self
                    .refuse_stale(format!(
                        "{}'s session ended before it had saved; nothing was {}",
                        self.agent, self.action
                    ))
                    .await;
            }
            _ => {}
        }
        Ok(())
    }

    /// After missed registry events: the session's row as it is now.
    async fn reread_row(&mut self) {
        self.baseline_stale |= !self.facts.delivered;
        self.last_update = None;
        self.changes += 1;
        let row = self.service.registry.get_session(self.session.clone());
        if let Some(row) = row.await {
            self.observe(row.status);
        }
    }

    /// Every registry event that is already there.
    async fn read_rows(&mut self) -> Result<(), MethodError> {
        loop {
            match self.rows.try_recv() {
                Ok(event) => self.row(event).await?,
                Err(broadcast::error::TryRecvError::Empty) => return Ok(()),
                Err(broadcast::error::TryRecvError::Lagged(_)) => self.reread_row().await,
                Err(broadcast::error::TryRecvError::Closed) => {
                    return Err(self.unobserved(registry_stopped()))
                }
            }
        }
    }

    /// Read the request's delivery and the agent's state from committed
    /// state, and before that every registry event that is already there.
    ///
    /// The harness's prompt event sets the session working in the registry
    /// before the delivery it confirms is committed. So once the snapshot
    /// shows the delivery, the save turn's first status is in the registry
    /// channel, read or not. Reading the channel empty here means a delivery
    /// is never judged against a status from before the save turn.
    async fn refresh(&mut self) -> Result<(), MethodError> {
        let state = self
            .service
            .org
            .snapshot()
            .await
            .map_err(|error| self.unobserved(AgentError::from(error).into()))?;
        self.read_rows().await?;
        let message = state.message(&self.message_id).ok_or_else(|| {
            AgentError::Internal(format!("save request {} was not found", self.message_id))
        })?;
        let attempt = message.last_attempt.as_ref().map(|last| last.attempt);
        if self.last_attempt != attempt {
            // A stale non-idle row can receive a paste without ever reporting
            // the previous turn's end. Judge each attempt only once.
            self.baseline_stale |= !self.facts.delivered && !self.facts.idle;
            self.last_attempt = attempt;
        }
        match message.status {
            DeliveryStatus::Delivered if !self.facts.delivered => {
                if self.baseline_stale {
                    self.before = self
                        .service
                        .stat(&self.memory)
                        .await
                        .map_err(|error| self.unobserved(error))?;
                    #[cfg(test)]
                    super::agent_handover_tests::sampled(&self.memory).await;
                }
                self.facts.mark_delivered();
            }
            DeliveryStatus::Failed => {
                return Err(refused(format!(
                    "the save request {} could not be delivered to {}: {}; nothing was {}",
                    self.message_id,
                    self.agent,
                    message.failure.as_deref().unwrap_or("no reason recorded"),
                    self.action
                )))
            }
            _ => {}
        }
        if !ready_in(&state, &self.agent, &self.session) {
            return self
                .refuse_stale(format!(
                    "{} is no longer ready in the session it was asked to save in; nothing was {}",
                    self.agent, self.action
                ))
                .await;
        }
        Ok(())
    }

    /// This job's session is gone or no longer ready. Unlike a timeout,
    /// leaving the request queued could spend a save turn in another session.
    async fn refuse_stale(&mut self, reason: String) -> Result<(), MethodError> {
        if !self.facts.delivered {
            self.service
                .execute(fail_save_request(
                    self.message_id,
                    "superseded: the seat is no longer ready in its original session",
                ))
                .await?;
        }
        Err(refused(reason))
    }

    /// A failed observation did not drain the registry. An unread turn end
    /// could be the save's own, so only the minute may unlock this retry.
    fn unobserved(&mut self, error: MethodError) -> MethodError {
        self.last_update = None;
        error
    }

    fn timed_out(&self) -> MethodError {
        let (agent, id, seconds) = (&self.agent, self.message_id, self.seconds);
        let reason = if !self.facts.delivered {
            format!(
                "the save request {id} was not delivered to {agent} in {seconds} s; \
                 `atm inbox --for {agent} --id {id}` shows what holds it; it stays queued and a \
                 later handover reuses it; `atm wake give-up {id}` cancels it"
            )
        } else if !self.facts.idle {
            let dialog = match (&self.pane, self.needs_input) {
                (Some(pane), true) => format!("; it waits at a dialog in {pane}"),
                _ => String::new(),
            };
            format!("{agent}'s save turn did not end in {seconds} s{dialog}")
        } else {
            format!(
                "{agent} was idle after the save request {id} and {} did not change in {seconds} s",
                self.memory.display()
            )
        };
        MethodError::new(
            error_code::TIMEOUT,
            format!("{reason}; nothing was {}", self.action),
        )
    }
}

fn evidence_unavailable(error: impl std::fmt::Display) -> String {
    format!("committed evidence unavailable ({error})")
}

// The watch is in commit order. Only its first new binding belongs to an
// unbound clear; a later lifecycle change cannot supply the missing proof.
#[derive(Debug, Default)]
pub(super) struct ResumeFacts {
    pub bound: Option<SessionId>,
    pub receipt: Option<SessionId>,
}

impl ResumeFacts {
    pub(super) fn apply(
        &mut self,
        event: &Envelope,
        agent: &AgentId,
        old: &SessionId,
        resume: MessageId,
    ) -> Result<Option<SessionId>, String> {
        let body = |key: &str| event.body.get(key).and_then(serde_json::Value::as_str);
        let session = || {
            body("session_id")
                .map(SessionId::new)
                .filter(|id| !id.is_pending() && id != old)
        };
        if lifecycle_of(event, agent) {
            if event.kind == "agent.session_bound" && self.bound.is_none() {
                self.bound = Some(session().ok_or("the agent left the cleared lifecycle")?);
            } else {
                return Err("the agent left the cleared lifecycle".into());
            }
        }
        let mismatched =
            || format!("start line {resume} was not confirmed in the replacement session");
        if body("message_id") == Some(resume.to_string().as_str()) {
            if event.kind == "msg.delivered" {
                self.receipt = Some(
                    session()
                        .filter(|_| body("confirmation") == Some("prompt_submit_exact_reference"))
                        .ok_or_else(mismatched)?,
                );
            } else if event.kind == "msg.delivery_failed" {
                if let Ok(Some(OrgEvent::MessageDeliveryFailed {
                    reason,
                    final_failure: true,
                    ..
                })) = OrgEvent::from_parts(&event.kind, &event.body)
                {
                    return Err(format!("start line {resume} failed: {reason}"));
                }
            }
        }
        match (&self.bound, &self.receipt) {
            (Some(bound), Some(receipt)) if bound == receipt => Ok(Some(bound.clone())),
            (Some(_), Some(_)) => Err(mismatched()),
            _ => Ok(None),
        }
    }
}

fn retry_expired(target: &SavedSeat, last: &str) -> AgentError {
    AgentError::Refused(format!(
        "clear retry window expired; last clear refusal: {}",
        target.refusal(last)
    ))
}

/// Committed lifecycle changes; the save/saved notices are not transitions.
fn lifecycle_of(event: &Envelope, id: &AgentId) -> bool {
    matches!(
        event.kind.as_str(),
        "agent.up_requested"
            | "agent.adopted"
            | "agent.pane_created"
            | "agent.session_bound"
            | "agent.session_lost"
            | "agent.editor_ready"
            | "agent.revalidation_requested"
            | "agent.clear_requested"
            | "agent.down"
            | "agent.stuck"
    ) && event
        .body
        .get("agent_id")
        .and_then(serde_json::Value::as_str)
        == Some(id.to_string().as_str())
}

/// Always advertised; with agents or persistence disabled it answers unavailable.
pub fn register_agent_handover_method(
    router: &mut MethodRouter,
    service: Handovers,
) -> Result<(), MethodError> {
    router.register("agent.handover", METHOD_DEADLINE, move |caller, params| {
        let service = service.clone();
        async move {
            let p: HandoverParams = parse_params(params)?;
            if !HANDOVER_TIMEOUT_MS.contains(&p.timeout_ms) {
                return Err(AgentError::InvalidParams(
                    "timeout_ms must be in 30000..=1800000".into(),
                )
                .into());
            }
            let result = service.request(p, caller).await?;
            serde_json::to_value(result)
                .map_err(|error| MethodError::new(error_code::INTERNAL, error.to_string()))
        }
    })
}

/// The handover policy flags a turn that ended at `share` percent.
fn at_the_line(share: f64, limits: &HandoverLimits, now: DateTime<Utc>) -> bool {
    let input = HandoverInput {
        context_percent: Some(share),
        idle_since: Some(now),
        // A turn end has no idle time, so what the agent waits for and the
        // away flag cannot change the answer.
        waits_for: WaitsFor::Agent,
        away: false,
        automatic: false,
    };
    handover_step(&input, limits, now) == HandoverStep::Flag(HandoverReason::ContextLine)
}

/// The note for an idle `session` at `share` percent, and whose agent it is:
/// addressed to the manager of the ready agent bound to that session, when
/// the handover policy flags the share. `None` when nothing is due.
pub(super) fn context_note(
    state: &OrgState,
    session: &SessionId,
    share: f64,
    limits: &HandoverLimits,
    now: DateTime<Utc>,
) -> Option<(AgentId, MessageContent)> {
    if !at_the_line(share, limits, now) {
        return None;
    }
    let agent = state.agents().find(|agent| {
        agent.status == AgentStatus::Ready && agent.session_id.as_ref() == Some(session)
    })?;
    let note = MessageContent {
        delivery_notice: None,
        from: Address::System,
        to: manager_address(&agent.id, agent.role.as_ref()).unwrap_or(Address::Owner),
        kind: MessageKind::Note,
        body: format!(
            "agent {} is at {share:.0}% of its context (line {}%). Hand it over: atm agent handover {}",
            agent.id, limits.context_line_percent, agent.id
        ),
        attachments: Vec::new(),
        task: None,
        post: None,
    };
    Some((agent.id.clone(), note))
}
