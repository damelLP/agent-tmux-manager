//! The handover watcher: at a turn end it sends the note at the context
//! line, or, for a seat whose role file switches it on, runs the handover
//! itself.
//!
//! One task decides both, so a seat never gets a note and a handover for the
//! same turn end. What is due is `atm_org::auto_handover`'s answer; this file
//! is its side effects. It adds no way to type into a pane and none to clear
//! one: an automatic handover is the handover on command, started by the
//! daemon, with the same admission, save request, guards and refusals.
//!
//! # What it looks at, and when
//!
//! It reads registry events only. For every session it keeps the last
//! status, share and background mark, the end of the last turn it saw
//! (a status that was not idle, then idle) and how many turns it saw end. A
//! session is looked at when a turn ends in it, when its share or its
//! background mark changes while it is idle after a turn end (a harness may
//! report the share after the turn's end), and at the time the policy asked
//! to look again. Events are taken one at a time, in order. A handover is
//! started only on the latest row: the registry is asked for the session
//! once more, and if its row is not the idle row that was judged (a turn has
//! started, background work has shown up, the share has moved) nothing is
//! started, and the event that is on its way brings the next look.
//!
//! # The switch
//!
//! The role file `.atm/roles/<name>.md` is read at every look, not taken from
//! the role recorded at `agent up`. So an edit takes effect at the seat's
//! next turn end, and removing `auto_handover` stops the daemon without a
//! respawn. No role file, an invalid one or one that cannot be read in time
//! is off: the seat gets the note at the default line.
//!
//! # An automatic handover
//!
//! - At most [`ATTEMPTS`] saves are asked for per session, one at a time.
//!   The shared saved job waits for a recoverable clear preflight without
//!   asking to save again. A handover that passed admission and cleared
//!   nothing is counted, and its note says which attempt it was. A session
//!   that was cleared is not asked again. A session whose start-line turn
//!   ends at or above its line is noted and excluded from both automatic
//!   rules for the whole session, so a large starting context cannot cause a
//!   loop.
//! - The count belongs to the agent and the session, and is kept while the
//!   daemon runs: a seat that returns to an earlier session finds that
//!   session's count, not a new one.
//! - After a counted failure the session is asked again only at a look that
//!   comes after a turn end newer than the attempt, or a minute after the
//!   attempt ended ([`LOOK_AGAIN`]). "Newer" compares registry update
//!   sequences: the watcher's turn end must follow the job's latest save
//!   update. The order in which the watcher receives the job's outcome and
//!   the turn end does not matter. A share or background change is not a
//!   turn end. Without both observations, only the minute applies.
//! - The minute's timer is not part of what lost registry events make the
//!   watcher forget. When it fires for a session the watcher no longer has a
//!   row of, the registry is asked: an idle row is looked at with the turn
//!   end its last handover started from, and a working one is left to its
//!   own turn end. If that lookup times out, look again in a minute.
//! - Preflight refusal queues no request, sends no note and returns the
//!   attempt uncounted; queue/audit failure after admission may leave a
//!   request and produces one failure note, counting the attempt. A seat whose
//!   screen vetoes a clear (a background helper still running) is refused at
//!   preflight:
//!   the turn that the helper's result starts ends later and brings the next
//!   look.
//! - Once admitted it reports through the same retained task as the command:
//!   one outcome note to the current manager, with the replacement binding
//!   and actual start-line receipt for a success. It replaces the line note.
//! - The save may take ten minutes at the context line, and until the cache
//!   expires for an idle seat.
//!
//! # Limits
//!
//! - After a daemon restart, a session with a recorded start line has its first turn end counted as "not worked"; at the line this excludes it from automatic handover for that session.
//! - Everything here is in memory. After a restart of `atmd` no turn end is
//!   on record, so nothing is done until a turn ends; a handover the restart
//!   cut off is lost with its note, and every session's attempts are counted
//!   from none again: the three-save cap does not hold across a restart.
//! - One record per session a handover was started in is kept until the
//!   daemon stops.
//! - A save request that was not delivered when its handover gave up stays
//!   queued, as for the handover on command: the daemon withdraws nothing.
//!   When what held it is gone it is typed, the agent saves, and nothing
//!   clears the session; for an idle seat that turn is paid for on a cold
//!   cache, which is what the idle rule is there to avoid. The owner's
//!   give-up cancels the request. This needs `cache_minutes` in a role file
//!   to happen to an idle seat.
//! - Even with all automatic rules off, every registry session's turn end
//!   copies the full organisation state; a Ready seat also reads its role
//!   file. Background work blocks handover, but not the note at the line.
//! - The role file is read on the watcher's own task with a five-second
//!   budget. A filesystem that hangs delays every look by that long;
//!   registry events missed meanwhile make the watcher forget what it saw.
//! - Whether the owner is away is not known yet: he is taken to be present.

use super::{
    agent_context::{detached_read, paths, read_files},
    agent_handover::{context_note, Deadline, HandoverParams, Handovers, NoteOrigin},
    start_line::is_start_line,
};
use crate::{
    registry::SessionEvent,
    server::methods::{CallContext, CallerId, MethodError},
};
use atm_core::{SessionId, SessionStatus, SessionView};
use atm_org::{
    auto_handover::{
        auto_step, handover_settings, AutoInput, AutoStep, HandoverSettings, LOOK_AGAIN,
    },
    idle::HandoverReason,
    Address, Agent, AgentId, AgentStatus, OrgCommand, OrgState,
};
use chrono::{DateTime, TimeDelta, Utc};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

/// How long the save of a handover at the context line may take: the
/// default of the handover on command.
const SAVE_TIMEOUT: Duration = Duration::from_secs(600);

/// How many saves one session is asked for without a command. Every one is
/// a turn nobody asked for, so a seat that never saves must not be asked
/// without end.
pub(super) const ATTEMPTS: u32 = 3;

/// The wall clock and its timers; tests put a clock they move by hand here.
pub(super) trait Timer: Send + Sync + 'static {
    fn now(&self) -> DateTime<Utc>;
    /// Resolves at `at`; at once when that time has passed.
    fn at(&self, at: DateTime<Utc>) -> Deadline;
    /// A handover that cleared nothing has told the watcher so.
    #[cfg(test)]
    fn reported(&self) {}
}

struct WallClock;

impl Timer for WallClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn at(&self, at: DateTime<Utc>) -> Deadline {
        let wait = at.signed_duration_since(Utc::now()).to_std();
        Box::pin(tokio::time::sleep(wait.unwrap_or_default()))
    }
}

/// How many start lines were delivered to `session` of `agent`.
pub(super) fn start_lines(state: &OrgState, agent: &AgentId, session: &SessionId) -> u32 {
    let delivered = state
        .inbox(&Address::Agent(agent.clone()))
        .into_iter()
        .filter(|message| {
            // Only a delivered message has a receipt.
            is_start_line(&message.content)
                && message.receipt.as_ref().map(|receipt| &receipt.session_id) == Some(session)
        })
        .count();
    u32::try_from(delivered).unwrap_or(u32::MAX)
}

/// Why a handover is run, in the words of its note.
pub(super) fn why(
    reason: HandoverReason,
    share: f64,
    settings: &HandoverSettings,
    idle: Duration,
) -> String {
    let line = settings.limits.context_line_percent;
    match (reason, settings.limits.cache) {
        (HandoverReason::ContextLine, _) | (_, None) => {
            format!("context {share:.0}%, line {line}%")
        }
        (_, Some(cache)) => format!(
            "idle {} min; nothing it waits for comes before its cache expires at {} min",
            idle.as_secs() / 60,
            cache.lifetime.as_secs() / 60
        ),
    }
}

/// What the watcher keeps of one session's handovers of its own, for as long
/// as the daemon runs: a seat that returns to an old session finds its count.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Tried {
    /// Saves the session was asked for. `u32::MAX` closes it: a handover
    /// runs in it or has cleared it, or it is excluded for starting at its
    /// line.
    pub used: u32,
    /// What was seen of the session when its last handover started: the turn
    /// ends by then, and the end of the last one. Both outlive `seen`.
    pub turn_ends: u32,
    pub idle_since: Option<DateTime<Utc>>,
    /// Set by a handover that passed admission and cleared nothing.
    pub retry: Option<Retry>,
}

/// When a session may be asked to save again after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Retry {
    /// The idle deadline: from then on, at any look.
    pub at: DateTime<Utc>,
    /// Before it, only on a turn end newer than this registry update.
    pub after: Option<u64>,
    /// The pending timer look, which may be delayed by an inconclusive lookup.
    pub wake: Option<DateTime<Utc>>,
}

fn minute_from(now: DateTime<Utc>) -> DateTime<Utc> {
    TimeDelta::from_std(LOOK_AGAIN)
        .ok()
        .and_then(|wait| now.checked_add_signed(wait))
        .unwrap_or(now)
}

impl Tried {
    /// A handover that cleared nothing gives the session back with `used` of
    /// its [`ATTEMPTS`] counted: one less than its own number after a
    /// preflight refusal (`admitted` is `None`), which asked for no save.
    /// A handover that cleared reports nothing, so its session stays closed.
    pub(super) fn ended(&mut self, used: u32, admitted: Option<Option<u64>>, now: DateTime<Utc>) {
        self.used = used;
        let at = minute_from(now);
        self.retry = admitted.filter(|_| used < ATTEMPTS).map(|after| Retry {
            at,
            after,
            wake: Some(at),
        });
    }

    /// No save may be asked for at this look: the attempts are used up or
    /// the session is closed, or a failed attempt is neither followed by a
    /// newer turn end nor a minute old. A share that moves is neither.
    pub(super) fn closed(&self, turn_end: Option<u64>, now: DateTime<Utc>) -> bool {
        self.used >= ATTEMPTS
            || self.retry.is_some_and(|retry| {
                now < retry.at
                    && !turn_end
                        .zip(retry.after)
                        .is_some_and(|(end, after)| end > after)
            })
    }
}

/// A handover that cleared nothing, as its task tells the watcher.
struct Ended {
    agent: AgentId,
    session: SessionId,
    used: u32,
    admitted: Option<Option<u64>>,
}

/// What the watcher has seen of one session.
#[derive(Debug, Clone, Copy)]
struct Row {
    status: SessionStatus,
    share: f64,
    /// The idle row shows background or scheduled work: the registry sets an
    /// activity on an idle row for nothing else.
    background: bool,
    /// The end of the last turn seen, while the session has been idle since.
    idle_since: Option<DateTime<Utc>>,
    turn_ends: u32,
    /// The registry update that ended this idle row's turn; no stamp from a lookup.
    turn_end: Option<u64>,
    /// When the policy asked to look again.
    wake: Option<DateTime<Utc>>,
    /// To be looked at.
    due: bool,
}

/// `view` is still the idle row that was judged at `share` percent.
pub(super) fn still_shows(view: &SessionView, share: f64, background: bool) -> bool {
    view.status == SessionStatus::Idle
        && view.context_percentage == share
        && view.activity_detail.is_some() == background
}

/// One automatic handover: whose, in which session, which of the session's
/// attempts, and why.
pub(super) struct Attempt {
    pub agent: AgentId,
    pub session: SessionId,
    pub number: u32,
    pub origin: NoteOrigin,
}

struct Watch {
    handovers: Handovers,
    timer: Arc<dyn Timer>,
    files: Arc<Semaphore>,
    rows: broadcast::Receiver<SessionEvent>,
    seen: HashMap<SessionId, Row>,
    /// The session each agent was last noted in.
    noted: BTreeMap<AgentId, SessionId>,
    /// Every session a handover was started in or that was excluded. Not
    /// part of `seen`: lost registry events do not lose a count or a retry.
    tried: HashMap<(AgentId, SessionId), Tried>,
    refused: mpsc::Sender<Ended>,
}

/// Starts the watcher for the agents `handovers` serves. Runs until `cancel`
/// or until the registry stops.
pub fn spawn_handover_watch(handovers: Handovers, cancel: CancellationToken) {
    spawn_watch(handovers, Arc::new(WallClock), cancel);
}

pub(super) fn spawn_watch(handovers: Handovers, timer: Arc<dyn Timer>, cancel: CancellationToken) {
    let (refused, mut refusals) = mpsc::channel(64);
    let mut watch = Watch {
        rows: handovers.registry.subscribe(),
        handovers,
        timer,
        files: Arc::new(Semaphore::new(1)),
        seen: HashMap::new(),
        noted: BTreeMap::new(),
        tried: HashMap::new(),
        refused,
    };
    tokio::spawn(async move {
        loop {
            let due = watch.seen.iter().find(|(_, row)| row.due);
            if let Some(session) = due.map(|(session, _)| session.clone()) {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = watch.look(&session) => {}
                }
                continue;
            }
            let rows = watch.seen.values().filter_map(|row| row.wake);
            let retries = watch.tried.values().filter_map(|tried| tried.retry?.wake);
            let wake = rows.chain(retries).min();
            let woken = match wake {
                Some(at) => watch.timer.at(at),
                None => Box::pin(std::future::pending()),
            };
            // In no order: a retry is gated by registry order, not by which of a
            // handover's end and the registry's events is taken first.
            tokio::select! {
                () = cancel.cancelled() => return,
                row = watch.rows.recv() => match row {
                    Ok(event) => watch.row(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => watch.lost(),
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = woken => watch.wake().await,
                Some(ended) = refusals.recv() => watch.ended(ended),
            }
        }
    });
}

impl Watch {
    fn row(&mut self, event: SessionEvent) {
        let (session, sequence) = match event {
            SessionEvent::Updated { session, sequence } => (session, sequence),
            SessionEvent::Removed { session_id, .. } => {
                self.seen.remove(&session_id);
                return;
            }
            SessionEvent::Registered { .. } => return,
        };
        let before = self.seen.get(&session.id).copied();
        let idle = session.status == SessionStatus::Idle;
        let ended = idle && before.is_some_and(|before| before.status != SessionStatus::Idle);
        let mut row = Row {
            status: session.status,
            share: session.context_percentage,
            background: session.activity_detail.is_some(),
            idle_since: None,
            turn_ends: before.map_or(0, |before| before.turn_ends),
            turn_end: None,
            wake: None,
            due: false,
        };
        if ended {
            row.idle_since = Some(self.timer.now());
            row.turn_ends = row.turn_ends.saturating_add(1);
            row.turn_end = Some(sequence);
            row.due = true;
        } else if let Some(before) = before.filter(|before| idle && before.idle_since.is_some()) {
            let changed = before.share != row.share || before.background != row.background;
            row.idle_since = before.idle_since;
            row.turn_end = before.turn_end;
            row.wake = before.wake;
            row.due = before.due || changed;
        }
        self.seen.insert(session.id.clone(), row);
    }

    /// Registry events were missed: forget what was seen, so that no turn
    /// end is made up from a stale status. What a session's handover started
    /// from was seen and stays. A retry whose minute has come is looked at again:
    /// its look may have been left to a turn end that is among the lost.
    fn lost(&mut self) {
        self.seen.clear();
        for retry in self
            .tried
            .values_mut()
            .filter_map(|tried| tried.retry.as_mut())
        {
            retry.wake.get_or_insert(retry.at);
        }
    }

    /// A handover cleared nothing: its session's count, and when to ask again.
    fn ended(&mut self, ended: Ended) {
        let now = self.timer.now();
        let key = (ended.agent, ended.session);
        let Some(tried) = self.tried.get_mut(&key) else {
            return;
        };
        tried.ended(ended.used, ended.admitted, now);
        // A turn newer than the attempt may have ended before this was told.
        let (tried, row) = (*tried, self.seen.get_mut(&key.1));
        if let Some(row) = row.filter(|row| row.idle_since.is_some() && tried.retry.is_some()) {
            row.due |= !tried.closed(row.turn_end, now);
        }
    }

    /// The time to look again has come for every session whose wake is due,
    /// and for every retry whose idle deadline is.
    async fn wake(&mut self) {
        let now = self.timer.now();
        for row in self.seen.values_mut() {
            if row.wake.is_some_and(|wake| wake <= now) {
                row.wake = None;
                row.due = true;
            }
        }
        let mut due = Vec::new();
        for (key, tried) in &mut self.tried {
            let retry = tried.retry.as_mut();
            if let Some(retry) = retry.filter(|retry| retry.wake.is_some_and(|at| at <= now)) {
                retry.wake = None;
                due.push((key.clone(), *tried));
            }
        }
        for (key, tried) in due {
            let session = &key.1;
            // A working row is left to its real turn end. A read that did
            // not answer is neither a missing row nor a reason to spin.
            if !self.seen.contains_key(session) {
                let read = self.handovers.registry.get_session(session.clone());
                let view = match tokio::time::timeout(Duration::from_secs(5), read).await {
                    Ok(Some(view)) => view,
                    Ok(None) => continue,
                    Err(_) => {
                        if let Some(retry) = self.tried.get_mut(&key).and_then(|t| t.retry.as_mut())
                        {
                            retry.wake = Some(minute_from(self.timer.now()));
                        }
                        continue;
                    }
                };
                let row = Row {
                    status: view.status,
                    share: view.context_percentage,
                    background: view.activity_detail.is_some(),
                    idle_since: None,
                    turn_ends: tried.turn_ends,
                    turn_end: None,
                    wake: None,
                    due: false,
                };
                self.seen.insert(session.clone(), row);
            }
            let row = self.seen.get_mut(session);
            if let Some(row) = row.filter(|row| row.status == SessionStatus::Idle) {
                // Idle now. The turn end its handover started from was seen;
                // none is made up.
                row.idle_since = row.idle_since.or(tried.idle_since);
                row.due = true;
            }
        }
    }

    /// What the seat's role file says now. Anything but a valid role file
    /// that was read in time is off.
    async fn settings(&self, state: &OrgState, agent: &Agent) -> HandoverSettings {
        let read = async {
            let (role_file, memory) = paths(state, agent)?;
            let (reading, name) = (role_file.clone(), agent.id.name.clone());
            let (role, _) = detached_read(self.files.clone(), &reading, move || {
                read_files(&role_file, &memory, &name)
            })
            .await?;
            Ok::<_, MethodError>(role)
        };
        let role = match read.await {
            Ok(role) => role,
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "Role file not read: no automatic handover");
                None
            }
        };
        // A role that parsed has valid handover keys.
        role.and_then(|role| handover_settings(&role.config).ok())
            .unwrap_or_default()
    }

    /// One look at an idle session after a turn end: the note at the line,
    /// a handover, a time to look again, or nothing.
    async fn look(&mut self, session: &SessionId) {
        let Some(row) = self.seen.get_mut(session) else {
            return;
        };
        row.due = false;
        let seen = *row;
        let org = self.handovers.org.clone();
        let state = match org.snapshot().await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "Handover watch skipped a turn end: organisation state unavailable");
                return;
            }
        };
        let Some(agent) = state.agents().find(|agent| {
            agent.status == AgentStatus::Ready && agent.session_id.as_ref() == Some(session)
        }) else {
            return;
        };
        let settings = self.settings(&state, agent).await;
        let now = self.timer.now();
        let key = (agent.id.clone(), session.clone());
        let tried = self.tried.get(&key).copied().unwrap_or_default();
        // Turn ends that were seen before registry events were lost happened.
        let turn_ends = seen.turn_ends.max(tried.turn_ends);
        if let Some(row) = self.seen.get_mut(session) {
            row.turn_ends = turn_ends;
        }
        let input = AutoInput {
            state: &state,
            agent: &agent.id,
            session,
            settings: &settings,
            context_percent: Some(seen.share),
            idle_since: seen.idle_since,
            background: seen.background,
            worked: turn_ends > start_lines(&state, &agent.id, session),
            attempted: tried.closed(seen.turn_end, now),
            // Nothing tells the daemon yet that the owner is away.
            away: false,
        };
        let step = auto_step(&input, now);
        match step {
            AutoStep::Nothing => {}
            AutoStep::LookAgainAt(at) => {
                if let Some(row) = self.seen.get_mut(session) {
                    row.wake = Some(at);
                }
            }
            AutoStep::Flag { look_again_at } => {
                if !input.worked {
                    self.tried.entry(key).or_default().used = u32::MAX;
                }
                if let Some(row) = self.seen.get_mut(session) {
                    row.wake = look_again_at.filter(|_| input.worked);
                }
                let note = context_note(&state, session, seen.share, &settings.limits, now);
                let Some((agent, mut note)) = note else {
                    return;
                };
                if !input.worked {
                    note.body.push_str(
                        " This session started above its line, so it will not be handed over automatically.",
                    );
                }
                if self.noted.get(&agent) == Some(session) {
                    return;
                }
                match org.execute(OrgCommand::SendMessage(note), now).await {
                    Ok(_) => {
                        self.noted.insert(agent, session.clone());
                    }
                    Err(error) => {
                        tracing::warn!(%agent, %error, "Context note was not recorded");
                    }
                }
            }
            AutoStep::Run { reason, give_up_at } => {
                // Only on the latest row: an event that is still on its way
                // (a new turn, background work) must not be overtaken.
                let latest = self.handovers.registry.get_session(session.clone()).await;
                if !latest.is_some_and(|row| still_shows(&row, seen.share, seen.background)) {
                    return;
                }
                // Both readers use the registry's sequence. Leave queued
                // rows for the normal per-event looks, including other seats' notes.
                let rows = self.rows.resubscribe();
                let give_up_at = give_up_at
                    .or_else(|| now.checked_add_signed(TimeDelta::from_std(SAVE_TIMEOUT).ok()?))
                    .unwrap_or(now);
                let left = give_up_at.signed_duration_since(now).to_std();
                let idle = seen
                    .idle_since
                    .map(|since| now.signed_duration_since(since));
                let idle = idle.and_then(|idle| idle.to_std().ok()).unwrap_or_default();
                // Closed while this one runs; its end reopens it or not.
                let running = Tried {
                    used: u32::MAX,
                    turn_ends,
                    idle_since: seen.idle_since,
                    retry: None,
                };
                self.tried.insert(key, running);
                let number = tried.used.saturating_add(1);
                let attempt = Attempt {
                    agent: agent.id.clone(),
                    session: session.clone(),
                    number,
                    origin: NoteOrigin::Automatic {
                        attempt: number,
                        why: why(reason, seen.share, &settings, idle),
                        idle_share: (reason != HandoverReason::ContextLine
                            && settings.limits.cache.is_some()
                            && seen.share.is_finite()
                            && seen.share > 0.)
                            .then_some(seen.share),
                    },
                };
                let deadline = self.timer.at(give_up_at);
                self.run(attempt, rows, left.unwrap_or_default(), deadline);
            }
        }
    }

    /// Run the shared job. Every end but a clear is reported to policy.
    fn run(
        &self,
        attempt: Attempt,
        rows: broadcast::Receiver<SessionEvent>,
        save: Duration,
        deadline: Deadline,
    ) {
        let (handovers, refused) = (self.handovers.clone(), self.refused.clone());
        #[cfg(test)]
        let timer = self.timer.clone();
        tokio::spawn(async move {
            let p = HandoverParams {
                agent: attempt.agent.clone(),
                respawn: false,
                caller_server: None,
                timeout_ms: u64::try_from(save.as_millis()).unwrap_or(u64::MAX),
            };
            let caller = CallContext {
                client_id: CallerId("atmd".into()),
                from_pane: None,
            };
            handovers.until_stopped(async {
                let admitted = match handovers.admit(p, caller, deadline, Some(&attempt.session), Some(rows)).await {
                    Ok(admitted) => {
                        let ended = handovers.finish_admitted(&attempt.agent, admitted, attempt.origin, None);
                        match ended.await {
                            Ok(()) => return,
                            Err(last_update) => Some(last_update),
                        }
                    }
                    Err(error) => {
                        tracing::debug!(agent = %attempt.agent, %error, "Automatic handover not admitted");
                        None
                    }
                };
                let used = attempt.number.saturating_sub(u32::from(admitted.is_none()));
                let (agent, session) = (attempt.agent, attempt.session);
                let _ = refused.send(Ended { agent, session, used, admitted }).await;
                #[cfg(test)]
                timer.reported();
            }).await;
        });
    }
}
