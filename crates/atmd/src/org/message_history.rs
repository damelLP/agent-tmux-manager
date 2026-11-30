//! A1's pure live-view history contract, serialized by A2's handle boundary.
//!
//! Pure history folds only applied envelopes, never decides/writes org commands.
//! The handle serializes updates and exposes a fold cursor; A2 owns ingestion.
//! Capture the startup high-water mark before enabling jobs; an attempt sequence
//! at or below that mark is Restarted regardless of wall-clock order. Supplied
//! recovery time starts missing observation continuity, not message sent_at.
//!
//! `snapshot` is read-only. Evaluate the real `next_delivery`, then explicitly
//! record consumption; a failed decision/update must not advance any clock.
//! A2's all-topic (`[]`) watch is the sole Applied writer. Sequences must be
//! contiguous, including unknown kinds: gaps error without advancing the cursor;
//! A2 recovers from that cursor. Duplicate sequences do not refold. B awaits
//! `folded` after execute, bounded by its work deadline, before snapshot/arm or
//! evidence acknowledgment. Synchronous handle calls take a short lock, not an actor.
//!
//! # Update writers
//!
//! | Update | Writer |
//! |---|---|
//! | Applied | A2 all-topic watch only |
//! | Observed / ObservationLost | A2 poller or B while reserved; shared converter |
//! | Activity | Accepted-event tap; evidence clock stamps receive time |
//! | Armed | B immediately after evidence.arm, using the same scope |
//! | Evidence | Recipient-slot holder immediately before each policy evaluation: A2 outside an attempt, B inside |
//! | Consumed | Recipient-slot holder that evaluated the step |
//! | Paste / Held / AttemptExited | B |
//! | OwnerRetry | A2 |
//! | RecoveryClaimed | Reserved Enter-only recovery executor |
//!
//! Recovery facts are process-local and never reconstructed from the log, a
//! hold diagnostic or visible text. Restart is never eligible, even after an
//! owner retry releases Restarted. A candidate/claim is only historical proof
//! of this daemon's input outcomes, not authorization to send Enter. The
//! executor revalidates identity, receipts, cancellation and every guard;
//! a claimed atomic view can only be revoked, never rearm eligibility.
//!
//! B arms evidence first, then history, before any input. If either fails, no
//! input is allowed; settle the committed attempt with definite no-effect evidence
//! or retain an unknown-outcome hold. Never roll back a successful evidence arm.

use super::{message_evidence::AttemptScope, messages::MessageError};
use crate::{control::reservation::PaneId, eventlog::OrgSequence};
use atm_core::{
    DialogState, Harness, InputState, ScreenFacts, SessionId, SessionStatus, TurnState,
};
use atm_org::{
    delivery::{
        delivery_in_flight, next_delivery, track_agent_not_ready, track_hold, track_stale_blocker,
        DeliveryPolicy, DeliveryStep, InputLine, LiveSession, PaneLiveness, RecipientLiveView,
        WaitReason,
    },
    Address, Agent, AgentId, AgentStatus, DeliveryReceipt, DeliveryStatus, Message, MessageId,
    OrgEvent, OrgState,
};
use chrono::{DateTime, TimeDelta, Utc};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
};
use tokio::sync::watch;

/// Owned applied state and live inputs; no lock/actor guard escapes the handle.
/// Owner-addressed messages are terminal and never need a delivery snapshot.
#[derive(Debug, Clone)]
pub struct DeliverySnapshot {
    pub message: Message,
    pub recipient: Agent,
    pub live: RecipientLiveView,
    /// Org log sequence of the applied DeliveryAttempted, not the attempt number.
    pub last_attempt_seq: Option<u64>,
    /// Executor diagnostic; latches probably_landed until new arm or matching retry.
    pub hold: Option<ExecutorHold>,
    /// Current FIFO predecessor, not a list of followers. While it is Some,
    /// `live.other_delivery_in_flight` is set, whether or not the predecessor
    /// was attempted yet.
    pub blocked_by: Option<MessageId>,
}

/// Unknown is potentially applied, never permission to retry the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectCertainty {
    NotStarted,
    Applied,
    Unknown,
}

/// Revocation-only view for the actor predicate; it never rechecks eligibility.
#[derive(Debug, Clone)]
pub(super) struct RecoveryGuard(Arc<AtomicBool>);

impl RecoveryGuard {
    /// A later veto cannot recall a key tmux already consumes: the ordinary
    /// guarded-key predicate-to-effect race remains, not human-input exclusion.
    pub(super) fn is_valid(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(super) fn revoke(&self) {
        self.0.store(false, Ordering::Release);
    }

    pub(super) fn registration(&self) -> Weak<AtomicBool> {
        Arc::downgrade(&self.0)
    }

    pub(super) fn revoke_registration(registration: &Option<Weak<AtomicBool>>) {
        if let Some(valid) = registration.as_ref().and_then(Weak::upgrade) {
            valid.store(false, Ordering::Release);
        }
    }

    pub(super) fn deregister(registration: &mut Option<Weak<AtomicBool>>, guard: &Self) {
        if registration
            .as_ref()
            .is_some_and(|old| old.ptr_eq(&guard.registration()))
        {
            *registration = None;
        }
    }
}

/// Executor-only reasons for retaining a potentially applied attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutorHold {
    #[cfg(test)]
    StagedMismatch,
    InputOutcomeUnknown,
    TokenVisible,
    /// The reference is on the screen and the attempt sent no Enter.
    EnterNotSent,
}

/// Raw inspection fact, before A1 attaches continuous GoneSince history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanePresence {
    Alive,
    Gone,
    Unknown,
}

/// Unique eligible parent row, resolved by A2/U8 before history observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionObservation {
    pub id: SessionId,
    pub harness: Harness,
    pub status: SessionStatus,
    /// Initial genuine-event provenance for LiveSession.last_event_at. Missing
    /// provenance cannot grant stale readiness. Activity wins after receipt;
    /// repeated polls never overwrite the activity clock, even with newer UTC.
    pub last_event_at: Option<DateTime<Utc>>,
}

/// Fresh neutral facts, not parser input or a permission to send keys.
/// Identity change/loss breaks empty/status continuity; unknown focus blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientObservation {
    pub pane: Option<PaneId>,
    pub session: Option<SessionObservation>,
    pub presence: PanePresence,
    pub facts: ScreenFacts,
    /// Additional empty-editor evidence only for the daemon's inbox pointer.
    pub(crate) inbox_paste: bool,
    pub copy_mode: Option<bool>,
    pub focused: Option<bool>,
}

/// Pure inputs in receive/apply order. IDs live on updates, not `record`, because
/// one applied envelope can affect an agent or several messages at once.
// Applied embeds the event directly. Boxing it touches every test that builds
// one; the role keys of the automatic handover took it over clippy's limit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum HistoryUpdate {
    /// Committed fact only; None advances the cursor for a skipped unknown kind.
    Applied {
        seq: u64,
        at: DateTime<Utc>,
        event: Option<OrgEvent>,
    },
    Observed {
        recipient: AgentId,
        observation: RecipientObservation,
    },
    /// Loss breaks observation continuity but is never positive pane death.
    ObservationLost { recipient: AgentId },
    /// Genuine event receive order; polls/discovery refreshes must not emit this.
    /// Accepted before the replay is complete, and never an error for an
    /// ordinary event: a session the history has never seen, one bound to no
    /// agent, no pane, an older time. Such an event is remembered or ignored.
    /// Only an event time outside the clock's range fails, because the tap's
    /// caller treats a failed write as a broken invariant.
    Activity {
        /// Stamped by evidence's clock at receipt, never at a later wake/drain.
        at: DateTime<Utc>,
        session_id: SessionId,
        pane: Option<PaneId>,
    },
    /// After this attempted sequence is applied and before input dispatch.
    /// For a delivered message this is a `Conflict`: evaluate again; its
    /// snapshot then answers `Complete`.
    Armed { scope: AttemptScope },
    /// Retained facts; absence/false is not permission to clear a prior latch.
    /// Only a new arm or explicit matching owner retry can release that latch.
    /// probably_landed for a message with no attempt is a `Conflict`.
    /// For a delivered message this is a `Conflict`: evaluate again; its
    /// snapshot then answers `Complete`.
    Evidence {
        id: MessageId,
        receipt: Option<DeliveryReceipt>,
        probably_landed: bool,
    },
    /// Successful serialized policy consumption; PasteNow resets hold, not paste time.
    /// Record it with the `now` of the snapshot the step was evaluated on: the
    /// step is checked against the policy at that instant. `Conflict` means the
    /// decision is no longer current (time moved, or an update arrived in
    /// between): take a new snapshot and evaluate again.
    Consumed { id: MessageId, step: DeliveryStep },
    /// Applied/Unknown records now and resets pane readiness before job release.
    /// NotStarted must never manufacture a paste timestamp. Paste never latches
    /// probably_landed by itself: B records Held for uncertain effects.
    /// While the current attempt is recorded NotStarted and no earlier attempt
    /// of the message was recorded Applied or Unknown, the evidence latch does
    /// not block it, whichever arrives first; a receipt still confirms.
    Paste {
        id: MessageId,
        pane: PaneId,
        certainty: EffectCertainty,
    },
    /// Latch probably_landed and this diagnostic for the matching attempted log
    /// sequence. Only an Armed for another attempt or a matching OwnerRetry
    /// releases it; the first Armed of this same attempt does not.
    /// For a delivered message this is a `Conflict`: evaluate again; its
    /// snapshot then answers `Complete`.
    Held {
        id: MessageId,
        attempt_seq: u64,
        hold: ExecutorHold,
    },
    /// Release only this matching attempt's transient hold, never its durable
    /// attempt count or late-receipt scopes. A stale attempt sequence refuses.
    /// For a delivered message this is a `Conflict`: evaluate again; its
    /// snapshot then answers `Complete`.
    OwnerRetry { id: MessageId, attempt_seq: u64 },
    /// Input certainties from the stopped original attempt, not its hold wording.
    AttemptExited {
        id: MessageId,
        attempt_seq: u64,
        paste: EffectCertainty,
        enter: EffectCertainty,
        cancelled: bool,
    },
    /// Consume a historical candidate once; this update never dispatches input.
    RecoveryClaimed {
        scope: AttemptScope,
        receipt: bool,
        cancelled: bool,
    },
}

#[derive(Debug, Clone)]
struct RecipientHistory {
    // A committed clear's start note; survives revalidation, not replacement.
    start_first: Option<MessageId>,
    observation: Option<RecipientObservation>,
    status_since: Option<DateTime<Utc>>,
    last_event_at: Option<DateTime<Utc>>,
    pane: PaneLiveness,
    input: InputLine,
    not_ready_since: Option<DateTime<Utc>>,
    running_turn_since: Option<DateTime<Utc>>,
    /// The last message attempted to it, until that one is delivered: the
    /// only one whose reference can be in its editor, because a paste needs
    /// an empty editor. Folded from applied events, so replay rebuilds it.
    last_attempted: Option<MessageId>,
}

impl Default for RecipientHistory {
    fn default() -> Self {
        Self {
            start_first: None,
            observation: None,
            status_since: None,
            last_event_at: None,
            pane: PaneLiveness::Unknown,
            input: InputLine::Unknown,
            not_ready_since: None,
            running_turn_since: None,
            last_attempted: None,
        }
    }
}

impl RecipientHistory {
    fn input_for(&self, message: &Message) -> InputLine {
        match &self.observation {
            Some(obs) if obs.inbox_paste && super::start_line::is_start_line(&message.content) => {
                InputLine::Unknown
            }
            _ => self.input,
        }
    }

    fn track_running(&mut self, running: bool, status: AgentStatus, now: DateTime<Utc>) {
        if running {
            self.running_turn_since.get_or_insert(now);
            self.not_ready_since = None;
        } else if self.running_turn_since.take().is_some() && status != AgentStatus::Ready {
            self.not_ready_since = Some(now);
        }
    }

    fn lose(&mut self, status: AgentStatus, now: DateTime<Utc>) {
        self.track_running(false, status, now);
        self.observation = None;
        self.status_since = None;
        self.last_event_at = None;
        self.pane = PaneLiveness::Unknown;
        self.input = InputLine::Unknown;
    }
}

/// A closed source can explain the editor without authorizing a retract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClosedReference {
    StartLine,
    Proven,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OriginalAttemptExit {
    attempt_seq: u64,
    paste: EffectCertainty,
    enter: EffectCertainty,
    cancelled: bool,
}

#[derive(Debug, Clone, Default)]
struct MessageContinuity {
    recovery_guard: Option<Weak<AtomicBool>>,
    original_exit: Option<OriginalAttemptExit>,
    /// Per-attempt revocation; neither a duplicate exit nor re-arm clears it.
    recovery_revoked: bool,
    /// Message-lifetime one-shot and uncertainty, never cleared by retry/arm.
    recovery_used: bool,
    prior_attempt_unproven: bool,
    last_attempt_seq: Option<u64>,
    restarted: bool,
    scope: Option<AttemptScope>,
    receipt: Option<DeliveryReceipt>,
    /// probably_landed, as the attempt sequence the latch was set for.
    latch: Option<u64>,
    hold: Option<ExecutorHold>,
    /// The attempt recorded `Paste { NotStarted }`: it typed nothing.
    no_effect_seq: Option<u64>,
    /// Some attempt may have typed something: it was recorded Applied or
    /// Unknown, the executor held it, or it predates this process and its
    /// record is gone. Never cleared.
    effect_possible: bool,
    hold_since: Option<DateTime<Utc>>,
    stale_since: Option<DateTime<Utc>>,
    stale_blocker: Option<WaitReason>,
}

impl MessageContinuity {
    fn revoke_recovery(&mut self) {
        self.recovery_revoked = true;
        RecoveryGuard::revoke_registration(&self.recovery_guard);
    }

    /// This message's own clocks and evidence, on top of its recipient's view.
    fn apply(&self, live: &mut RecipientLiveView) {
        live.hold_since = self.hold_since;
        live.stale_blocker_since = self.stale_since;
        live.last_attempt_before_start = self.restarted;
        live.confirmation = self.receipt.clone();
        // While the current attempt typed nothing and no earlier attempt may
        // have, activity in the session cannot be ours, so the latch does not
        // block. This is read here, not folded into the latch, so the order in
        // which the latch and the paste record arrive does not matter. After
        // any possible effect every latch stays in force: the activity may be
        // that paste landing late.
        let untyped = !self.effect_possible
            && self.no_effect_seq.is_some()
            && self.no_effect_seq == self.last_attempt_seq;
        live.probably_landed = self.latch.is_some() && !untyped;
    }
}

/// Historical eligibility only: no screen match or hold diagnostic is proof.
fn recovery_eligible(
    message: &Message,
    recipient: &Agent,
    track: &MessageContinuity,
    scope: &AttemptScope,
    startup_high_water: u64,
    receipt: bool,
    cancelled: bool,
) -> bool {
    let Some(exit) = track.original_exit else {
        return false;
    };
    !receipt
        && !cancelled
        && !exit.cancelled
        && !track.recovery_revoked
        && !track.recovery_used
        && !track.prior_attempt_unproven
        && !track.restarted
        && scope.attempt_seq > startup_high_water
        && track.last_attempt_seq == Some(scope.attempt_seq)
        && track.scope.as_ref() == Some(scope)
        && exit.attempt_seq == scope.attempt_seq
        && exit.paste == EffectCertainty::Applied
        && exit.enter == EffectCertainty::NotStarted
        && message.id == scope.message_id
        && message.content.to == Address::Agent(scope.recipient.clone())
        && message.status == DeliveryStatus::Delivering
        && message.receipt.is_none()
        && track.receipt.is_none()
        && message
            .last_attempt
            .as_ref()
            .is_some_and(|attempt| attempt.pane == scope.pane.as_str())
        && recipient.id == scope.recipient
        && recipient.status == AgentStatus::Ready
        && recipient.pane.as_deref() == Some(scope.pane.as_str())
        && recipient.session_id == scope.session_id
        && scope.excluded_sessions.len() == usize::from(recipient.excluded_session_id.is_some())
        && recipient
            .excluded_session_id
            .as_ref()
            .is_none_or(|id| scope.excluded_sessions.contains(id))
        && recipient
            .role
            .as_ref()
            .is_none_or(|role| role.config.harness == scope.harness)
}

/// A recipient's open messages as any one of them sees the others.
#[derive(Debug, Clone, Copy, Default)]
struct Queue {
    /// The first two attempted, unconfirmed messages: enough to find one that
    /// is not the message asking.
    in_flight: [Option<MessageId>; 2],
    head: Option<MessageId>,
    start_first: Option<MessageId>,
}

impl Queue {
    /// Another attempted, unconfirmed message: the reservation.
    fn other_in_flight(&self, id: MessageId) -> Option<MessageId> {
        self.in_flight
            .iter()
            .flatten()
            .copied()
            .find(|other| *other != id)
    }

    /// The reservation first, else the older FIFO head if `id` is not itself
    /// in flight: its retry must not wait on an unattempted head.
    /// Either one is the policy's veto (`other_delivery_in_flight`), so a
    /// follower is answered `Wait(OtherDelivery)` and `Consumed` refuses its
    /// paste: FIFO holds before any first attempt too. That wait is no hold:
    /// a follower's readiness budget and stale-blocker bound start when it
    /// becomes the head, not while it waits its turn.
    fn blocked_by(&self, id: MessageId) -> Option<MessageId> {
        // A reserved attempt cannot straddle clear. An older retry may
        // still have a historical attempt, but cannot veto the start note.
        if let Some(start) = self.start_first {
            return (start != id).then_some(start);
        }
        self.other_in_flight(id).or(self
            .head
            .filter(|head| *head < id && !self.in_flight.contains(&Some(id))))
    }
}

/// New stale-blocker clocks, computed before any of them is written.
type ShortClocks = Vec<(MessageId, Option<DateTime<Utc>>, Option<WaitReason>)>;

/// The one agent an applied event can change. Exhaustive on purpose: a new
/// event kind must say here whether it names an agent.
fn named_agent(event: &OrgEvent) -> Option<&AgentId> {
    match event {
        OrgEvent::AgentUpRequested { agent_id, .. }
        | OrgEvent::AgentPaneCreated { agent_id, .. }
        | OrgEvent::AgentAdopted { agent_id, .. }
        | OrgEvent::AgentSessionBound { agent_id, .. }
        | OrgEvent::AgentSessionLost { agent_id }
        | OrgEvent::AgentEditorReady { agent_id }
        | OrgEvent::AgentRevalidationRequested { agent_id }
        | OrgEvent::AgentClearRequested { agent_id }
        | OrgEvent::AgentStuck { agent_id, .. }
        | OrgEvent::AgentDown { agent_id, .. } => Some(agent_id),
        OrgEvent::ProjectRegistered { .. }
        | OrgEvent::PaneReleased { .. }
        | OrgEvent::PaneServerRetired(_)
        | OrgEvent::PaneRebindVerified(_)
        | OrgEvent::MessageSent(_)
        | OrgEvent::PeerMessageReceived(_)
        | OrgEvent::MessageDeliveryAttempted { .. }
        | OrgEvent::MessageDelivered { .. }
        | OrgEvent::MessageDeliveryFailed { .. }
        | OrgEvent::MessageRead { .. }
        | OrgEvent::TaskCreated(_)
        | OrgEvent::TaskAssigned(_)
        | OrgEvent::TaskStateChanged(_)
        | OrgEvent::TaskSubmitted(_)
        | OrgEvent::TaskReviewStarted(_)
        | OrgEvent::TaskVerdict(_)
        | OrgEvent::TaskAttached(_)
        | OrgEvent::TaskReminded(_)
        | OrgEvent::TaskFlagged(_)
        | OrgEvent::TaskCostRecorded(_)
        | OrgEvent::TaskUsageObserved(_)
        | OrgEvent::SessionSummary(_)
        | OrgEvent::SessionProcess(_)
        | OrgEvent::ControlSent(_)
        | OrgEvent::ControlSpawned(_)
        | OrgEvent::ControlKilled(_)
        | OrgEvent::DecisionRequested(_)
        | OrgEvent::DecisionTakenProvisionally(_)
        | OrgEvent::DecisionResolved(_)
        | OrgEvent::DecisionOverruled(_)
        | OrgEvent::DecisionExpired { .. }
        | OrgEvent::DecisionWithdrawn(_)
        // Audits name an agent but do not change delivery continuity.
        | OrgEvent::AgentSaveRequested { .. }
        | OrgEvent::AgentSaved { .. }
        | OrgEvent::AgentModelChanged(_)
        // Owner policy changes no agent's continuity.
        | OrgEvent::OwnerAway(_)
        | OrgEvent::OwnerBack(_)
        | OrgEvent::OwnerRelaySet(_)
        | OrgEvent::OwnerDigestCreated(_)
        // Channel facts name no agent's continuity; a wake is a `msg.sent`.
        | OrgEvent::ChannelPosted(_)
        | OrgEvent::ChannelRouted(_)
        | OrgEvent::ChannelSeen(_)
        | OrgEvent::ChannelPostEdited(_)
        | OrgEvent::ChannelPostRemoved(_)
        | OrgEvent::ChannelReacted(_)
        // Peer registrations never change a local agent's continuity.
        | OrgEvent::JournalIncarnationSet { .. }
        | OrgEvent::PeerBound(_)
        | OrgEvent::PeerSeatsInstalled(_) => None,
    }
}

/// The applied facts of an agent that its live continuity depends on.
type AgentFacts = (
    AgentStatus,
    Option<String>,
    Option<SessionId>,
    Option<SessionId>,
);

fn agent_facts(agent: &Agent) -> AgentFacts {
    (
        agent.status,
        agent.pane.clone(),
        agent.session_id.clone(),
        agent.excluded_session_id.clone(),
    )
}

/// Pure projection, not an org command writer. Every clock and replay boundary
/// is supplied. Updates are transactional: invalid input/arithmetic cannot leave
/// partially updated continuity or advance the applied cursor.
///
/// An update costs what it touches, not what the log holds. `Applied` is
/// validated and then folded in place. Every other update computes what can
/// fail first, on a staged copy of the one recipient entry it changes, and
/// writes afterwards. Clocks are refreshed only for a recipient's open
/// messages (queued or delivering), never for delivered or failed ones.
#[derive(Debug, Clone)]
pub struct MessageHistory {
    state: Arc<OrgState>,
    cursor: u64,
    sequence: OrgSequence,
    startup_high_water: u64,
    recovery_time: DateTime<Utc>,
    policy: DeliveryPolicy,
    recipients: BTreeMap<AgentId, RecipientHistory>,
    /// Per recipient, in FIFO order: its messages that can still be scheduled.
    open: BTreeMap<AgentId, BTreeSet<MessageId>>,
    messages: BTreeMap<MessageId, MessageContinuity>,
    activity: HashMap<SessionId, (Option<PaneId>, DateTime<Utc>)>,
    pastes: HashMap<PaneId, DateTime<Utc>>,
}

impl MessageHistory {
    #[must_use]
    pub fn new(
        startup_high_water: u64,
        recovery_time: DateTime<Utc>,
        policy: DeliveryPolicy,
    ) -> Self {
        Self::with_sequence(
            OrgSequence::default(),
            startup_high_water,
            recovery_time,
            policy,
        )
    }

    pub(super) fn with_sequence(
        sequence: OrgSequence,
        startup_high_water: u64,
        recovery_time: DateTime<Utc>,
        policy: DeliveryPolicy,
    ) -> Self {
        Self {
            state: Arc::new(OrgState::default()),
            cursor: 0,
            sequence,
            startup_high_water,
            recovery_time,
            policy,
            recipients: BTreeMap::new(),
            open: BTreeMap::new(),
            messages: BTreeMap::new(),
            activity: HashMap::new(),
            pastes: HashMap::new(),
        }
    }

    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    fn replayed(&self) -> Result<(), MessageError> {
        if self.cursor < self.startup_high_water {
            return Err(MessageError::Unavailable(
                "message history replay is incomplete".into(),
            ));
        }
        Ok(())
    }

    fn start_first(&self, recipient: &AgentId) -> Option<MessageId> {
        let start = self.recipients.get(recipient)?.start_first?;
        self.open.get(recipient)?.contains(&start).then_some(start)
    }

    fn open_ordered(&self, recipient: &AgentId) -> Result<Vec<MessageId>, MessageError> {
        self.replayed()?;
        let start = self.start_first(recipient);
        let fifo = self.open.get(recipient).into_iter().flatten().copied();
        Ok(start
            .into_iter()
            .chain(fifo.filter(|id| Some(*id) != start))
            .collect())
    }

    /// The recipient's last attempted message while it is not delivered.
    pub(super) fn last_attempted(
        &self,
        recipient: &AgentId,
    ) -> Result<Option<Message>, MessageError> {
        self.replayed()?;
        let id = self
            .recipients
            .get(recipient)
            .and_then(|h| h.last_attempted);
        Ok(id.and_then(|id| self.state.message(&id)).cloned())
    }

    /// Replay reconstructs the binding, never the executor's input certainties.
    fn closed_reference(&self, recipient: &AgentId, id: MessageId) -> Option<ClosedReference> {
        let message = self.state.message(&id)?;
        if self.recipients.get(recipient)?.last_attempted != Some(id)
            || message.status != DeliveryStatus::Failed
            || self.state.agent(recipient)?.pane.as_deref()? != message.last_attempt.as_ref()?.pane
        {
            return None;
        }
        if super::start_line::is_start_line(&message.content) {
            return Some(ClosedReference::StartLine);
        }
        let track = self.messages.get(&id)?;
        // ReadMessages commits this cancellation before the separate read event.
        let ack_cancelled = message.failure.as_deref().is_some_and(|reason| {
            reason.starts_with("recipient acknowledged; automatic delivery cancelled")
        });
        let proven = message.read_at.is_none()
            && !ack_cancelled
            && !track.prior_attempt_unproven
            && !track.recovery_used
            && track.original_exit.is_some_and(|e| {
                !e.cancelled
                    && e.paste == EffectCertainty::Applied
                    && e.enter == EffectCertainty::NotStarted
            });
        Some(if proven {
            ClosedReference::Proven
        } else {
            ClosedReference::Manual
        })
    }

    fn queue(&self, recipient: &AgentId) -> Queue {
        let Some(open) = self.open.get(recipient) else {
            return Queue::default();
        };
        let mut in_flight = open.iter().copied().filter(|id| {
            self.state
                .message(id)
                .is_some_and(|message| delivery_in_flight(message, recipient))
        });
        Queue {
            in_flight: [in_flight.next(), in_flight.next()],
            head: open.first().copied(),
            start_first: self.start_first(recipient),
        }
    }

    /// The live view all of a recipient's messages share at `now`; the veto
    /// and each message's own continuity are added by the caller. `history`
    /// may be a staged copy.
    fn shared_live(
        &self,
        message: &Message,
        agent: &Agent,
        history: Option<&RecipientHistory>,
        now: DateTime<Utc>,
    ) -> RecipientLiveView {
        let mut live = RecipientLiveView::new(message, agent, std::iter::empty());
        if let Some(history) = history {
            live.agent_not_ready_since = history
                .not_ready_since
                .map(|since| since.max(self.recovery_time));
            live.running_turn_since = history.running_turn_since;
            live.pane = history.pane;
            live.input_line = history.input_for(message);
            if let Some(obs) = &history.observation {
                live.copy_mode = obs.copy_mode;
                live.owner_focused = obs.focused.unwrap_or(true);
                live.dialog_open = match obs.facts.dialog {
                    DialogState::None => Some(false),
                    DialogState::Permission
                    | DialogState::FolderTrust { .. }
                    | DialogState::Other => Some(true),
                    _ => None,
                };
                live.session = obs.session.as_ref().map(|row| LiveSession {
                    status: row.status,
                    status_since: history.status_since.unwrap_or(now),
                    // No provenance must remain busy, not become stale from polls.
                    last_event_at: history.last_event_at.unwrap_or(now),
                });
            }
        }
        live.last_paste_at = agent
            .pane
            .as_deref()
            .and_then(|pane| PaneId::parse(pane).ok())
            .and_then(|pane| self.pastes.get(&pane).copied())
            .or(Some(self.recovery_time));
        live
    }

    pub fn snapshot(
        &self,
        id: MessageId,
        now: DateTime<Utc>,
    ) -> Result<DeliverySnapshot, MessageError> {
        self.replayed()?;
        let message = self
            .state
            .message(&id)
            .ok_or_else(|| MessageError::NotFound(format!("message {id} was not found")))?;
        let Address::Agent(recipient) = &message.content.to else {
            return Err(MessageError::Refused(
                "only agent messages have delivery snapshots".into(),
            ));
        };
        let agent = self
            .state
            .agent(recipient)
            .ok_or_else(|| MessageError::NotFound(format!("agent {recipient} was not found")))?;
        let terminal = MessageContinuity::default();
        let track = match self.messages.get(&id) {
            Some(track) => track,
            // Delivered is terminal: its continuity was dropped.
            None if message.status == DeliveryStatus::Delivered => &terminal,
            None => return Err(MessageError::Internal("message continuity missing".into())),
        };
        let queue = self.queue(recipient);
        let mut live = self.shared_live(message, agent, self.recipients.get(recipient), now);
        live.other_delivery_in_flight = queue.blocked_by(id).is_some();
        track.apply(&mut live);
        Ok(DeliverySnapshot {
            message: message.clone(),
            recipient: agent.clone(),
            live,
            last_attempt_seq: track.last_attempt_seq,
            blocked_by: queue.blocked_by(id),
            hold: track.hold,
        })
    }

    /// A historical prerequisite only, never permission to dispatch input.
    pub fn recovery_candidate(
        &self,
        id: MessageId,
        now: DateTime<Utc>,
    ) -> Result<Option<AttemptScope>, MessageError> {
        let snapshot = self.snapshot(id, now)?;
        let Some(track) = self.messages.get(&id) else {
            return Ok(None);
        };
        let Some(scope) = track.scope.as_ref() else {
            return Ok(None);
        };
        Ok(recovery_eligible(
            &snapshot.message,
            &snapshot.recipient,
            track,
            scope,
            self.startup_high_water,
            false,
            false,
        )
        .then(|| scope.clone()))
    }

    pub(super) fn claim_recovery(
        &mut self,
        scope: AttemptScope,
        receipt: bool,
        cancelled: bool,
        now: DateTime<Utc>,
    ) -> Result<RecoveryGuard, MessageError> {
        let id = scope.message_id;
        self.record(
            HistoryUpdate::RecoveryClaimed {
                scope,
                receipt,
                cancelled,
            },
            now,
        )?;
        let guard = RecoveryGuard(Arc::new(AtomicBool::new(true)));
        self.track(id)?.recovery_guard = Some(guard.registration());
        Ok(guard)
    }

    pub(super) fn deregister_recovery(&mut self, id: MessageId, guard: &RecoveryGuard) {
        if let Some(track) = self.messages.get_mut(&id) {
            RecoveryGuard::deregister(&mut track.recovery_guard, guard);
        }
    }

    fn revoke_recoveries(&mut self) {
        for track in self.messages.values_mut() {
            track.revoke_recovery();
        }
    }

    #[cfg(test)]
    pub(super) fn recovery_registrations(&self) -> usize {
        self.messages
            .values()
            .filter(|track| track.recovery_guard.is_some())
            .count()
    }

    /// All-or-nothing without copying the history: see the type's docs.
    pub fn record(
        &mut self,
        update: HistoryUpdate,
        now: DateTime<Utc>,
    ) -> Result<(), MessageError> {
        self.update(update, now)
    }

    /// Continuity exists for an agent-addressed message until it is delivered.
    fn track(&mut self, id: MessageId) -> Result<&mut MessageContinuity, MessageError> {
        let delivered = (self.state.message(&id))
            .is_some_and(|message| message.status == DeliveryStatus::Delivered);
        self.messages.get_mut(&id).ok_or_else(|| {
            if delivered {
                MessageError::Conflict(format!("message {id} is already delivered"))
            } else {
                MessageError::NotFound(format!("message {id} was not found"))
            }
        })
    }

    /// Forget event times no recipient can use: older than `stale_after`, of a
    /// session that no agent is bound to and no stored observation names. A
    /// bound session keeps its time, however old: after an observation loss
    /// that time is what lets a stuck Working row go stale again.
    fn prune_activity(&mut self, at: DateTime<Utc>) {
        let Ok(stale_after) = TimeDelta::from_std(self.policy.settings().stale_after) else {
            return;
        };
        let bound = self.state.agents().filter_map(|a| a.session_id.as_ref());
        let observed = (self.recipients.values())
            .filter_map(|history| Some(&history.observation.as_ref()?.session.as_ref()?.id));
        let kept: HashSet<&SessionId> = bound.chain(observed).collect();
        self.activity.retain(|session, (_, seen)| {
            kept.contains(session)
                || seen
                    .checked_add_signed(stale_after)
                    .is_none_or(|stale_at| stale_at >= at)
        });
    }

    fn matching_attempt(
        &mut self,
        id: MessageId,
        seq: u64,
    ) -> Result<&mut MessageContinuity, MessageError> {
        let track = self.track(id)?;
        if track.last_attempt_seq != Some(seq) {
            return Err(MessageError::Conflict(
                "message attempt sequence does not match".into(),
            ));
        }
        Ok(track)
    }

    fn revoke_recovery(&mut self, recipient: &AgentId) {
        for id in self.open.get(recipient).into_iter().flatten() {
            if let Some(track) = self.messages.get_mut(id) {
                track.revoke_recovery();
            }
        }
    }

    /// Restart the stale-blocker clocks of the recipient's open messages, and
    /// their holds too when `hold` is set.
    fn reset_clocks(&mut self, recipient: &AgentId, hold: bool) {
        for id in self.open.get(recipient).into_iter().flatten() {
            if let Some(track) = self.messages.get_mut(id) {
                if hold {
                    track.hold_since = None;
                }
                track.stale_since = None;
                track.stale_blocker = None;
            }
        }
    }

    /// The stale-blocker clocks of the recipient's open messages under
    /// `history`, which may be a staged copy. `reset` restarts them first.
    /// Nothing is written, so a failure changes no clock, and a recipient with
    /// no open message evaluates nothing.
    fn short_clocks(
        &self,
        recipient: &AgentId,
        history: &RecipientHistory,
        reset: bool,
        now: DateTime<Utc>,
    ) -> Result<ShortClocks, MessageError> {
        let Some(open) = self.open.get(recipient).filter(|open| !open.is_empty()) else {
            return Ok(vec![]);
        };
        let agent = self
            .state
            .agent(recipient)
            .ok_or_else(|| MessageError::NotFound(format!("agent {recipient} was not found")))?;
        let queue = self.queue(recipient);
        let mut shared = None;
        let mut clocks = Vec::with_capacity(open.len());
        for id in open {
            let (Some(message), Some(track)) = (self.state.message(id), self.messages.get(id))
            else {
                continue;
            };
            let mut live: RecipientLiveView = shared
                .get_or_insert_with(|| self.shared_live(message, agent, Some(history), now))
                .clone();
            live.input_line = history.input_for(message);
            live.other_delivery_in_flight = queue.blocked_by(*id).is_some();
            track.apply(&mut live);
            let mut previous = track.stale_blocker;
            if reset {
                live.stale_blocker_since = None;
                previous = None;
            }
            track_stale_blocker(&mut live, &mut previous, now, &self.policy)
                .map_err(|error| MessageError::Internal(error.to_string()))?;
            clocks.push((*id, live.stale_blocker_since, previous));
        }
        Ok(clocks)
    }

    fn set_short_clocks(&mut self, clocks: ShortClocks) {
        for (id, since, blocker) in clocks {
            if let Some(track) = self.messages.get_mut(&id) {
                track.stale_since = since;
                track.stale_blocker = blocker;
            }
        }
    }

    /// Fold one applied event. `OrgState::apply` validates before it changes
    /// anything and this history holds the only reference to the state, so
    /// nothing is copied; nothing after the apply can fail.
    fn fold(&mut self, seq: u64, at: DateTime<Utc>, event: &OrgEvent) -> Result<(), MessageError> {
        let named = named_agent(event);
        let before = named.and_then(|id| self.state.agent(id)).map(agent_facts);
        let before_harness = named
            .and_then(|id| self.state.agent(id)?.role.as_ref())
            .map(|role| role.config.harness);
        Arc::make_mut(&mut self.state)
            .apply(seq, at, event)
            .map_err(|error| MessageError::Internal(error.to_string()))?;
        if let Some((id, after)) =
            named.and_then(|id| Some((id, agent_facts(self.state.agent(id)?))))
        {
            let history = self.recipients.entry(id.clone()).or_default();
            match event {
                OrgEvent::AgentClearRequested { .. } => {
                    // queue_start_line reuses an already open line.
                    history.start_first =
                        self.open.get(id).into_iter().flatten().copied().find(|id| {
                            self.state
                                .message(id)
                                .is_some_and(|m| super::start_line::is_start_line(&m.content))
                        });
                }
                OrgEvent::AgentUpRequested { .. }
                | OrgEvent::AgentAdopted { .. }
                | OrgEvent::AgentPaneCreated { .. }
                | OrgEvent::AgentDown { .. } => history.start_first = None,
                _ => {}
            }
            track_agent_not_ready(
                &mut history.not_ready_since,
                before.as_ref().map(|old| old.0),
                after.0,
                at,
            );
            let moved = before
                .as_ref()
                .is_none_or(|old| (&old.1, &old.2, &old.3) != (&after.1, &after.2, &after.3));
            // A committed adoption starts a new binding even if it reuses both IDs.
            if moved || matches!(event, OrgEvent::AgentAdopted { .. }) {
                history.last_attempted = None;
            }
            if moved {
                history.lose(after.0, at);
                // A paste time is kept only while some agent holds its pane.
                if let Some(left) = before.as_ref().and_then(|old| old.1.as_deref()) {
                    if self.state.agent_for_pane(left).is_none() {
                        if let Ok(pane) = PaneId::parse(left) {
                            self.pastes.remove(&pane);
                        }
                    }
                }
            }
            if history.running_turn_since.is_some() {
                history.not_ready_since = None;
            }
            let status_changed = before.as_ref().is_some_and(|old| old.0 != after.0);
            let harness_changed = before_harness
                != self
                    .state
                    .agent(id)
                    .and_then(|agent| agent.role.as_ref())
                    .map(|role| role.config.harness);
            if moved || status_changed || harness_changed {
                self.revoke_recovery(id);
            }
            if moved || status_changed {
                self.reset_clocks(id, status_changed);
            }
        }
        let id = match event {
            OrgEvent::MessageSent(_) | OrgEvent::PeerMessageReceived(_) => MessageId::new(seq),
            OrgEvent::MessageDeliveryAttempted { message_id, .. }
            | OrgEvent::MessageDelivered { message_id, .. }
            | OrgEvent::MessageDeliveryFailed { message_id, .. } => *message_id,
            _ => return Ok(()),
        };
        let Some(message) = self.state.message(&id) else {
            return Ok(());
        };
        // Owner and system messages are never scheduled: no continuity.
        let Address::Agent(recipient) = &message.content.to else {
            return Ok(());
        };
        let before = self.start_first(recipient);
        let open = self.open.entry(recipient.clone()).or_default();
        let previous_head = before.or_else(|| open.first().copied());
        let is_open = matches!(
            message.status,
            DeliveryStatus::Queued | DeliveryStatus::Delivering
        );
        if is_open {
            open.insert(id);
        } else {
            open.remove(&id);
        }
        if let Some(history) = self.recipients.get_mut(recipient) {
            match event {
                OrgEvent::MessageDeliveryAttempted { .. } => history.last_attempted = Some(id),
                OrgEvent::MessageDelivered { .. } if history.last_attempted == Some(id) => {
                    history.last_attempted = None;
                }
                _ => {}
            }
            if !is_open && history.start_first == Some(id) {
                history.start_first = None;
            } else if is_open
                && history.start_first.is_none()
                && matches!(event, OrgEvent::MessageSent(content) if match self.state.agent(recipient).map(|a| a.status) {
                    Some(AgentStatus::Clearing) => super::start_line::is_start_line(content),
                    Some(AgentStatus::Starting) => super::start_line::is_resume_line(content),
                    _ => false,
                })
            {
                history.start_first = Some(id);
            }
        }
        let head = self
            .start_first(recipient)
            .or_else(|| self.open.get(recipient)?.first().copied());
        if seq > self.startup_high_water && head != previous_head {
            // A live promotion starts a fresh readiness budget even if nobody
            // consumed the replayed follower's wait. During replay the head
            // keeps its recovery-time budget instead.
            if let Some(track) = head.and_then(|head| self.messages.get_mut(&head)) {
                track.hold_since = None;
            }
        }
        if message.status == DeliveryStatus::Delivered {
            // Terminal. A failed message keeps its continuity instead: a late
            // receipt may still confirm it.
            if let Some(track) = self.messages.get_mut(&id) {
                track.revoke_recovery();
            }
            self.messages.remove(&id);
            return Ok(());
        }
        let replayed = seq <= self.startup_high_water;
        let track = self
            .messages
            .entry(id)
            .or_insert_with(|| MessageContinuity {
                hold_since: replayed.then_some(self.recovery_time),
                ..MessageContinuity::default()
            });
        if matches!(event, OrgEvent::MessageDeliveryAttempted { .. }) {
            track.revoke_recovery();
            if let Some(previous) = track.last_attempt_seq {
                track.prior_attempt_unproven |= track.original_exit.is_none_or(|exit| {
                    exit.attempt_seq != previous
                        || exit.cancelled
                        || exit.paste != EffectCertainty::NotStarted
                        || exit.enter != EffectCertainty::NotStarted
                });
            }
            track.prior_attempt_unproven |= replayed;
            track.original_exit = None;
            track.recovery_revoked = false;
            track.last_attempt_seq = Some(seq);
            track.restarted = replayed;
            track.effect_possible |= replayed;
        }
        if matches!(event, OrgEvent::MessageDeliveryFailed { .. }) {
            track.revoke_recovery();
        }
        Ok(())
    }

    fn update(&mut self, update: HistoryUpdate, now: DateTime<Utc>) -> Result<(), MessageError> {
        // The replay itself and the tap, which runs from the first connection,
        // come before the watermark. Every other update is a live input or a
        // decision, and means nothing until the replay is complete.
        if !matches!(
            update,
            HistoryUpdate::Applied { .. } | HistoryUpdate::Activity { .. }
        ) {
            self.replayed()?;
        }
        match update {
            HistoryUpdate::Applied { seq, at, event } => {
                if self.sequence.contains(seq) && seq <= self.cursor {
                    return Ok(());
                }
                if self.sequence.expected_next(self.cursor) != Some(seq) {
                    return Err(MessageError::Conflict(
                        "message history sequence gap".into(),
                    ));
                }
                if let Some(event) = event {
                    self.fold(seq, at, &event)?;
                }
                self.cursor = seq;
            }
            HistoryUpdate::Observed {
                recipient,
                observation,
            } => {
                let agent = self.state.agent(&recipient).ok_or_else(|| {
                    MessageError::NotFound(format!("agent {recipient} was not found"))
                })?;
                if observation
                    .pane
                    .as_ref()
                    .is_some_and(|pane| agent.pane.as_deref() != Some(pane.as_str()))
                    || (observation.presence != PanePresence::Unknown && observation.pane.is_none())
                    || observation.session.as_ref().is_some_and(|row| {
                        agent.excluded_session_id.as_ref() == Some(&row.id)
                            || agent.session_id.as_ref().is_some_and(|id| id != &row.id)
                    })
                {
                    return Err(MessageError::Conflict(
                        "observation does not match recipient identity".into(),
                    ));
                }
                // Staged: the stored entry changes only after the clocks are known.
                let mut history = self.recipients.get(&recipient).cloned().unwrap_or_default();
                let same_source = history.observation.as_ref().is_some_and(|old| {
                    old.pane == observation.pane
                        && old.session.as_ref().map(|s| (&s.id, s.harness))
                            == observation.session.as_ref().map(|s| (&s.id, s.harness))
                });
                let same_status = same_source
                    && history.status_since.is_some()
                    && history.pane == PaneLiveness::Alive
                    && observation.presence == PanePresence::Alive
                    && history
                        .observation
                        .as_ref()
                        .and_then(|o| o.session.as_ref().map(|s| s.status))
                        == observation.session.as_ref().map(|s| s.status);
                if !same_source {
                    history.track_running(false, agent.status, now);
                    history.input = InputLine::Unknown;
                    history.pane = PaneLiveness::Unknown;
                    history.last_event_at = observation.session.as_ref().and_then(|row| {
                        self.activity
                            .get(&row.id)
                            .filter(|(pane, _)| pane.is_none() || pane == &observation.pane)
                            .map(|(_, at)| *at)
                            .or(row.last_event_at)
                    });
                }
                if !same_status {
                    history.status_since = observation
                        .session
                        .as_ref()
                        .filter(|_| observation.presence == PanePresence::Alive)
                        .map(|_| now);
                }
                history.pane = match observation.presence {
                    PanePresence::Alive => PaneLiveness::Alive,
                    PanePresence::Gone => match history.pane {
                        PaneLiveness::GoneSince(at) => PaneLiveness::GoneSince(at),
                        _ => PaneLiveness::GoneSince(now),
                    },
                    PanePresence::Unknown => PaneLiveness::Unknown,
                };
                let idle =
                    observation.facts.turn == TurnState::NotRunning || observation.inbox_paste;
                let continued = history
                    .observation
                    .as_ref()
                    .is_some_and(|old| old.inbox_paste == observation.inbox_paste);
                history.input = if observation.presence != PanePresence::Alive {
                    InputLine::Unknown
                } else {
                    match (observation.facts.input, idle, &observation.facts.dialog) {
                        (InputState::Draft, _, _) => InputLine::NonEmpty,
                        (InputState::Empty, true, DialogState::None) => {
                            match (history.input, continued) {
                                (InputLine::EmptySince(at), true) => InputLine::EmptySince(at),
                                _ => InputLine::EmptySince(now),
                            }
                        }
                        _ => InputLine::Unknown,
                    }
                };
                history.track_running(
                    observation.presence == PanePresence::Alive
                        && observation.facts.turn == TurnState::Running,
                    agent.status,
                    now,
                );
                let revoke = !same_source || observation.presence != PanePresence::Alive;
                history.observation = Some(observation);
                let clocks = self.short_clocks(&recipient, &history, !same_status, now)?;
                if revoke {
                    self.revoke_recovery(&recipient);
                }
                self.recipients.insert(recipient, history);
                self.set_short_clocks(clocks);
            }
            HistoryUpdate::ObservationLost { recipient } => {
                let status = self
                    .state
                    .agent(&recipient)
                    .ok_or_else(|| {
                        MessageError::NotFound(format!("agent {recipient} was not found"))
                    })?
                    .status;
                let history = self.recipients.get_mut(&recipient).ok_or_else(|| {
                    MessageError::NotFound(format!("agent {recipient} was not found"))
                })?;
                history.lose(status, now);
                self.reset_clocks(&recipient, false);
                self.revoke_recovery(&recipient);
            }
            HistoryUpdate::Activity {
                session_id,
                pane,
                at,
            } => {
                // Staged per matching recipient: all clocks are known before
                // any entry is written.
                let mut staged = vec![];
                for (recipient, history) in &self.recipients {
                    // No pane means "not reported": the session id alone
                    // matches. A reported pane must be the observed one.
                    if history.observation.as_ref().is_some_and(|obs| {
                        pane.as_ref()
                            .is_none_or(|pane| obs.pane.as_ref() == Some(pane))
                            && obs.session.as_ref().is_some_and(|row| row.id == session_id)
                    }) {
                        let mut history = history.clone();
                        history.last_event_at = Some(at);
                        let clocks = self.short_clocks(recipient, &history, false, now)?;
                        staged.push((recipient.clone(), history, clocks));
                    }
                }
                for (recipient, history, clocks) in staged {
                    self.recipients.insert(recipient, history);
                    self.set_short_clocks(clocks);
                }
                if !self.activity.contains_key(&session_id) {
                    // The map can only grow here, so this is where it is pruned.
                    self.prune_activity(at);
                }
                // A pane-less event never erases the pane a session reported.
                let pane = pane.or_else(|| self.activity.get(&session_id)?.0.clone());
                self.activity.insert(session_id, (pane, at));
            }
            HistoryUpdate::Armed { scope } => {
                let message = self.state.message(&scope.message_id).ok_or_else(|| {
                    MessageError::NotFound(format!("message {} was not found", scope.message_id))
                })?;
                if message.content.to != Address::Agent(scope.recipient.clone())
                    || message
                        .last_attempt
                        .as_ref()
                        .is_none_or(|attempt| attempt.pane != scope.pane.as_str())
                    || scope
                        .session_id
                        .as_ref()
                        .is_some_and(|id| scope.excluded_sessions.contains(id))
                {
                    return Err(MessageError::Conflict(
                        "attempt scope does not match applied attempt".into(),
                    ));
                }
                let track = self.matching_attempt(scope.message_id, scope.attempt_seq)?;
                if let Some(old) = &track.scope {
                    if old.attempt_seq == scope.attempt_seq {
                        return if old == &scope {
                            Ok(())
                        } else {
                            Err(MessageError::Conflict(
                                "attempt is already armed with another scope".into(),
                            ))
                        };
                    }
                }
                if track.restarted {
                    return Err(MessageError::Conflict(
                        "replayed attempt requires owner resolution".into(),
                    ));
                }
                // An arm releases the latch of an earlier attempt. A latch set
                // for this same attempt (Held before its first arm) stays.
                if track.latch != Some(scope.attempt_seq) {
                    track.latch = None;
                    track.hold = None;
                }
                track.scope = Some(scope);
            }
            HistoryUpdate::Evidence {
                id,
                receipt,
                probably_landed,
            } => {
                let track = self.track(id)?;
                if probably_landed {
                    // Nothing can have landed before an attempt, and the policy
                    // would refuse that state for ever with nothing to release it.
                    // A copy before the new arm still belongs to the old scope,
                    // even if the next attempt has already been folded.
                    let attempt = track
                        .scope
                        .as_ref()
                        .map(|scope| scope.attempt_seq)
                        .or(track.last_attempt_seq)
                        .ok_or_else(|| {
                            MessageError::Conflict("message has no attempt that could land".into())
                        })?;
                    track.latch.get_or_insert(attempt);
                    if track
                        .scope
                        .as_ref()
                        .is_some_and(|scope| Some(scope.attempt_seq) == track.last_attempt_seq)
                    {
                        track.revoke_recovery();
                    }
                }
                if receipt.is_some() {
                    track.revoke_recovery();
                    track.receipt = receipt;
                }
            }
            HistoryUpdate::Consumed { id, step } => {
                let snapshot = self.snapshot(id, now)?;
                let expected = next_delivery(&snapshot.message, &snapshot.live, now, &self.policy)
                    .map_err(|error| MessageError::Internal(error.to_string()))?;
                if expected != step {
                    return Err(MessageError::Conflict(
                        "consumed step is not the current policy decision".into(),
                    ));
                }
                let mut live = snapshot.live;
                track_hold(&mut live, &step, now);
                // A delivered message has no clocks left to move.
                if let Some(track) = self.messages.get_mut(&id) {
                    track.hold_since = live.hold_since;
                    track.stale_since = live.stale_blocker_since;
                    if track.stale_since.is_none() {
                        track.stale_blocker = None;
                    }
                }
            }
            HistoryUpdate::Paste {
                id,
                pane,
                certainty,
            } => {
                let message = self
                    .state
                    .message(&id)
                    .ok_or_else(|| MessageError::NotFound(format!("message {id} was not found")))?;
                if message
                    .last_attempt
                    .as_ref()
                    .is_none_or(|attempt| attempt.pane != pane.as_str())
                {
                    return Err(MessageError::Conflict(
                        "paste does not match applied attempted pane".into(),
                    ));
                }
                if let Some(track) = self.messages.get_mut(&id) {
                    if certainty == EffectCertainty::NotStarted {
                        track.no_effect_seq = track.last_attempt_seq;
                    } else {
                        track.effect_possible = true;
                    }
                }
                if certainty != EffectCertainty::NotStarted {
                    let mut changed = vec![];
                    for (recipient, history) in &mut self.recipients {
                        if history
                            .observation
                            .as_ref()
                            .is_some_and(|obs| obs.pane.as_ref() == Some(&pane))
                        {
                            history.input = InputLine::Unknown;
                            history.status_since = None;
                            changed.push(recipient.clone());
                        }
                    }
                    for recipient in changed {
                        self.reset_clocks(&recipient, false);
                    }
                    self.pastes.insert(pane, now);
                }
            }
            HistoryUpdate::Held {
                id,
                attempt_seq,
                hold,
            } => {
                let track = self.matching_attempt(id, attempt_seq)?;
                track.latch = Some(attempt_seq);
                track.hold = Some(hold);
                track.effect_possible = true;
            }
            HistoryUpdate::AttemptExited {
                id,
                attempt_seq,
                paste,
                enter,
                cancelled,
            } => {
                let track = self.matching_attempt(id, attempt_seq)?;
                let exit = OriginalAttemptExit {
                    attempt_seq,
                    paste,
                    enter,
                    cancelled,
                };
                let conflicting = track.original_exit.is_some_and(|old| old != exit);
                if cancelled || conflicting {
                    track.revoke_recovery();
                }
                // The first exit stays retained, but conflicting input certainty
                // must not disappear when a later attempt resets revocation.
                track.prior_attempt_unproven |= conflicting;
                track.original_exit.get_or_insert(exit);
            }
            HistoryUpdate::RecoveryClaimed {
                scope,
                receipt,
                cancelled,
            } => {
                let snapshot = self.snapshot(scope.message_id, now)?;
                let high_water = self.startup_high_water;
                let track = self.track(scope.message_id)?;
                if !recovery_eligible(
                    &snapshot.message,
                    &snapshot.recipient,
                    track,
                    &scope,
                    high_water,
                    receipt,
                    cancelled,
                ) {
                    return Err(MessageError::Conflict("no retained recovery proof".into()));
                }
                track.recovery_used = true;
            }
            HistoryUpdate::OwnerRetry { id, attempt_seq } => {
                let track = self.matching_attempt(id, attempt_seq)?;
                track.revoke_recovery();
                track.restarted = false;
                track.latch = None;
                track.hold = None;
            }
        }
        Ok(())
    }
}

/// Short-lock serialized A1 history. A2 owns the sole Applied writer and wiring.
#[derive(Debug, Clone)]
pub struct MessageHistoryHandle {
    inner: Arc<HistoryBackend>,
}

#[derive(Debug)]
enum HistoryBackend {
    Disabled(String),
    Live {
        state: Box<Mutex<MessageHistory>>,
        cursor: watch::Sender<u64>,
        sequence: OrgSequence,
    },
}

/// Poisoned state cannot leave an already-issued actor guard valid.
fn history_state(
    state: &Mutex<MessageHistory>,
) -> Result<MutexGuard<'_, MessageHistory>, MessageError> {
    match state.lock() {
        Ok(state) => Ok(state),
        Err(poisoned) => {
            poisoned.into_inner().revoke_recoveries();
            Err(MessageError::Unavailable(
                "message history lock poisoned".into(),
            ))
        }
    }
}

impl MessageHistoryHandle {
    /// Construct before enabling A2 jobs; replay from zero through the startup
    /// high-water mark before scheduling. This starts no task or org writer.
    pub fn new(
        startup_high_water: u64,
        recovery_time: DateTime<Utc>,
        policy: DeliveryPolicy,
    ) -> Result<Self, MessageError> {
        Ok(Self::with_sequence(
            OrgSequence::default(),
            startup_high_water,
            recovery_time,
            policy,
        ))
    }

    pub(crate) fn with_sequence(
        sequence: OrgSequence,
        startup_high_water: u64,
        recovery_time: DateTime<Utc>,
        policy: DeliveryPolicy,
    ) -> Self {
        Self {
            inner: Arc::new(HistoryBackend::Live {
                state: Box::new(Mutex::new(MessageHistory::with_sequence(
                    sequence,
                    startup_high_water,
                    recovery_time,
                    policy,
                ))),
                cursor: watch::channel(0).0,
                sequence,
            }),
        }
    }

    /// Wait for the sole watch writer's fold. B bounds this by its work deadline;
    /// no mutex is held over the wait and notifications cannot miss prior folds.
    pub async fn folded(&self, seq: u64) -> Result<(), MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live {
                cursor, sequence, ..
            } => {
                if seq != 0 && !sequence.contains(seq) {
                    return Err(MessageError::Conflict(format!(
                        "sequence {seq} is outside the organisation journal"
                    )));
                }
                let mut receiver = cursor.subscribe();
                receiver
                    .wait_for(|cursor| *cursor >= seq)
                    .await
                    .map_err(|_| {
                        MessageError::Unavailable("message history fold channel closed".into())
                    })?;
                Ok(())
            }
        }
    }

    #[must_use]
    pub fn disabled(reason: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(HistoryBackend::Disabled(reason.into())),
        }
    }

    pub fn snapshot(
        &self,
        id: MessageId,
        now: DateTime<Utc>,
    ) -> Result<DeliverySnapshot, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => history_state(state)?.snapshot(id, now),
        }
    }

    pub(super) fn open_ordered(&self, recipient: &AgentId) -> Result<Vec<MessageId>, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => history_state(state)?.open_ordered(recipient),
        }
    }

    /// The one message whose reference can be in the recipient's editor
    /// (s3-5c): its last attempted message, while that is not delivered.
    pub(super) fn last_attempted(
        &self,
        recipient: &AgentId,
    ) -> Result<Option<Message>, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => history_state(state)?.last_attempted(recipient),
        }
    }

    /// Check the source again after capture. Replay reconstructs its binding,
    /// but never the original executor's proof that only its paste landed.
    pub(super) fn closed_reference(
        &self,
        recipient: &AgentId,
        id: MessageId,
    ) -> Result<Option<ClosedReference>, MessageError> {
        let HistoryBackend::Live { state, .. } = self.inner.as_ref() else {
            return Ok(None);
        };
        Ok(history_state(state)?.closed_reference(recipient, id))
    }

    /// Read-only retained-facts query; S5 must supply every fresh input guard.
    pub fn recovery_candidate(
        &self,
        id: MessageId,
        now: DateTime<Utc>,
    ) -> Result<Option<AttemptScope>, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => history_state(state)?.recovery_candidate(id, now),
        }
    }

    pub(super) fn claim_recovery(
        &self,
        scope: AttemptScope,
        receipt: bool,
        cancelled: bool,
        now: DateTime<Utc>,
    ) -> Result<RecoveryGuard, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => {
                history_state(state)?.claim_recovery(scope, receipt, cancelled, now)
            }
        }
    }

    pub(super) fn deregister_recovery(&self, id: MessageId, guard: &RecoveryGuard) {
        if let HistoryBackend::Live { state, .. } = self.inner.as_ref() {
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.deregister_recovery(id, guard);
        }
    }

    pub(super) fn revoke_recovery(&self, id: MessageId) -> Result<(), MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => {
                if let Some(track) = history_state(state)?.messages.get_mut(&id) {
                    track.revoke_recovery();
                }
                Ok(())
            }
        }
    }

    pub(crate) fn revoke_recoveries(&self) -> Result<(), MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => {
                history_state(state)?.revoke_recoveries();
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(super) fn recovery_registrations(&self) -> Result<usize, MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, .. } => {
                Ok(history_state(state)?.recovery_registrations())
            }
        }
    }

    pub fn record(&self, update: HistoryUpdate, now: DateTime<Utc>) -> Result<(), MessageError> {
        match self.inner.as_ref() {
            HistoryBackend::Disabled(reason) => Err(MessageError::Unavailable(reason.clone())),
            HistoryBackend::Live { state, cursor, .. } => {
                let mut state = history_state(state)?;
                state.record(update, now)?;
                cursor.send_replace(state.cursor());
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod recovery_lock_tests {
    use super::*;

    #[test]
    fn recovery_poisoned_handle_refuses_candidate() {
        let now = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let history = MessageHistoryHandle::new(0, now, DeliveryPolicy::default()).unwrap();
        let HistoryBackend::Live { state, .. } = history.inner.as_ref() else {
            panic!("expected live test history");
        };
        // Synthetic: isolate registry failure handling, not eligibility. Only
        // the production claim method constructs a view for an input executor.
        let view = RecoveryGuard(Arc::new(AtomicBool::new(true)));
        state.lock().unwrap().messages.insert(
            MessageId::new(1),
            MessageContinuity {
                recovery_guard: Some(view.registration()),
                ..MessageContinuity::default()
            },
        );
        let poisoned = std::panic::catch_unwind(|| {
            let _guard = state.lock().unwrap();
            panic!("Synthetic: poison the history lock");
        });
        assert!(poisoned.is_err());
        assert!(matches!(
            history.recovery_candidate(MessageId::new(1), now),
            Err(MessageError::Unavailable(_))
        ));
        assert!(
            !view.is_valid(),
            "a poisoned history left its actor guard valid"
        );
        history.deregister_recovery(MessageId::new(1), &view);
        assert_eq!(
            state
                .lock()
                .unwrap_err()
                .into_inner()
                .recovery_registrations(),
            0
        );
    }

    #[test]
    fn recovery_stale_deregister_preserves_other_token() {
        let old = RecoveryGuard(Arc::new(AtomicBool::new(false)));
        let current = RecoveryGuard(Arc::new(AtomicBool::new(true)));
        let mut registration = Some(current.registration());
        RecoveryGuard::deregister(&mut registration, &old);
        assert!(registration.is_some());
        assert!(current.is_valid());
        RecoveryGuard::deregister(&mut registration, &current);
        assert!(registration.is_none());
    }
}
