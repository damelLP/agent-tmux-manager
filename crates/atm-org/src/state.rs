//! In-memory fold. Apply checks references and identity invariants, not policy.
//!
//! Known limit: the fold trusts an overrule's frozen redo list and is not
//! idempotent for duplicated or hand-made overrule facts. The single writer
//! freezes the started impact, emits nothing for an exact repeat and refuses a
//! changed answer, so it cannot produce such facts.

use crate::{peer_seats::ListUpdate, *};
use atm_core::{HostId, Money, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApplyError {
    #[error(transparent)]
    InvalidId(#[from] IdError),
    #[error("unknown project {0}")]
    UnknownProject(ProjectId),
    #[error("unknown agent {0}")]
    UnknownAgent(AgentId),
    #[error("unknown message {0}")]
    UnknownMessage(MessageId),
    #[error("message {0} already exists")]
    DuplicateMessage(MessageId),
    #[error("invalid delivery notice: {0}")]
    InvalidDeliveryNotice(&'static str),
    #[error("invalid or duplicate peer note")]
    InvalidPeerNote,
    #[error("duplicate journal incarnation")]
    DuplicateIncarnation,
    #[error("peer binding precedes the journal incarnation")]
    BindWithoutIncarnation,
    #[error("duplicate peer binding")]
    DuplicatePeerBind,
    #[error("seat list is not from the bound peer")]
    PeerSeatsWrongPeer,
    #[error("invalid peer seat list")]
    InvalidPeerSeats,
    #[error("seat list contradicts the installed peer list")]
    ConflictingPeerSeats,
    #[error("seat list does not extend the installed peer list")]
    AlreadyHeldPeerSeats,
    #[error("delivery notice already exists: {0:?}")]
    DuplicateDeliveryNotice(DeliveryNotice),
    #[error("unknown task {0}")]
    UnknownTask(TaskId),
    #[error("task {0} already exists")]
    DuplicateTask(TaskId),
    #[error("pane {pane} is held by {holder}")]
    PaneOccupied { pane: String, holder: AgentId },
    #[error("pane {pane} is not held by {agent_id}")]
    ReleaseUnbound { pane: String, agent_id: AgentId },
    #[error("unknown decision {0}")]
    UnknownDecision(DecisionId),
    #[error("decision {0} already exists")]
    DuplicateDecision(DecisionId),
    #[error("invalid return digest: {0}")]
    InvalidDigest(String),
    #[error("unknown post {0}")]
    UnknownPost(MessageId),
    #[error("unknown task notice slot {0:?}")]
    UnknownNoticeSlot(NoticeKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Starting,
    Ready,
    Clearing,
    Stuck,
    Down,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub id: AgentId,
    pub role: Option<RoleSpec>,
    pub status: AgentStatus,
    pub pane: Option<String>,
    pub session_id: Option<SessionId>,
    /// Pre-clear binding ignored by session reports until a new binding or reset.
    pub excluded_session_id: Option<SessionId>,
    pub reason: Option<String>,
    pub updated_at: DateTime<Utc>,
    /// When the current binding was recorded: the time of the
    /// `agent.session_bound`, or `agent.adopted` with a session, that set
    /// `session_id`. `None` without a binding.
    pub bound_at: Option<DateTime<Utc>>,
}
impl Agent {
    fn new(id: AgentId, ts: DateTime<Utc>) -> Self {
        Self {
            id,
            role: None,
            status: AgentStatus::Starting,
            pane: None,
            session_id: None,
            excluded_session_id: None,
            reason: None,
            updated_at: ts,
            bound_at: None,
        }
    }
    fn transition(&mut self, status: AgentStatus, ts: DateTime<Utc>) {
        self.status = status;
        self.updated_at = ts;
        self.reason = None;
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    pub root: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Queued,
    Delivering,
    Delivered,
    Failed,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryAttempt {
    pub attempt: u32,
    pub pane: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub session_id: SessionId,
    pub confirmation: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: MessageId,
    pub content: MessageContent<MessageAuthor>,
    pub origin: Option<PeerOrigin>,
    pub sent_at: DateTime<Utc>,
    pub status: DeliveryStatus,
    pub read_at: Option<DateTime<Utc>>,
    pub last_attempt: Option<DeliveryAttempt>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub receipt: Option<DeliveryReceipt>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub failure: Option<String>,
    pub failed_at: Option<DateTime<Utc>>,
}

impl Message {
    fn new(
        id: MessageId,
        sent_at: DateTime<Utc>,
        content: MessageContent<MessageAuthor>,
        origin: Option<PeerOrigin>,
    ) -> Self {
        let owner = content.to == Address::Owner;
        Self {
            id,
            content,
            origin,
            sent_at,
            status: if owner {
                DeliveryStatus::Delivered
            } else {
                DeliveryStatus::Queued
            },
            read_at: None,
            last_attempt: None,
            last_attempt_at: None,
            receipt: None,
            delivered_at: owner.then_some(sent_at),
            failure: None,
            failed_at: None,
        }
    }
}

/// One daemon-observed tmux server incarnation, not caller metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReleaseServer {
    pub pid: std::num::NonZeroU32,
    pub started: std::num::NonZeroU64,
}

/// Evidence from a verified adopt of a previously released pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRebind {
    pub agent_id: AgentId,
    pub pane: String,
    pub server: ReleaseServer,
}

/// Unbounded in-memory state: every message and latest summary per session is
/// retained. No compaction, clock, environment or I/O is involved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgState {
    projects: BTreeMap<ProjectId, Project>,
    agents: BTreeMap<AgentId, Agent>,
    registrations: BTreeMap<u64, AgentId>,
    incarnation: Option<Incarnation>,
    bound_peer: Option<PeerBound>,
    installed_peer_seats: Option<PeerSeats>,
    released_panes: BTreeMap<String, Option<ReleaseServer>>,
    messages: BTreeMap<MessageId, Message>,
    peer_messages: HashMap<(HostId, u64), MessageId>,
    pub(crate) tasks: BTreeMap<u64, Task>,
    // Evidence for the current accepted result, rebuilt from the old verdict rows.
    pub(crate) accepted_result_reviews: BTreeMap<TaskId, TaskId>,
    pub(crate) costs: crate::cost::CostLedger,
    pub(crate) reports: crate::report::ReportLedger,
    ever_assigned: BTreeSet<TaskId>,
    pub(crate) redo_history: crate::decision_redo::RedoHistory,
    pub(crate) return_history: crate::return_digest::ReturnHistory,
    summaries: HashMap<SessionId, SessionSummary>,
    processes: HashMap<SessionId, SessionProcess>,
    decisions: BTreeMap<DecisionId, Decision>,
    pub(crate) owner: OwnerState,
    pub(crate) channel: crate::channel::ChannelIndex,
    pub(crate) notices: crate::task_notices::NoticeIndex,
}
impl OrgState {
    /// Choose an unregistered folder slug, then the first free -2, -3, ...
    /// suffix. This does not reserve it: the single writer must register it.
    #[must_use]
    pub fn free_project_id(&self, dir_name: &str) -> ProjectId {
        let base = ProjectId::from_folder(dir_name);
        let mut candidate = base.clone();
        for (index, _) in self.projects.iter().enumerate() {
            if !self.projects.contains_key(&candidate) {
                return candidate;
            }
            candidate = base.suffixed(index);
        }
        // N stored projects cannot occupy all N+1 distinct candidates. If every
        // checked candidate was occupied, this last candidate must be free.
        candidate
    }

    #[must_use]
    pub fn incarnation(&self) -> Option<&Incarnation> {
        self.incarnation.as_ref()
    }

    #[must_use]
    pub fn bound_peer(&self) -> Option<&PeerBound> {
        self.bound_peer.as_ref()
    }

    pub fn own_seat_entries(&self) -> impl Iterator<Item = (&AgentId, u64)> + '_ {
        self.registrations
            .iter()
            .map(|(&number, name)| (name, number))
    }

    #[must_use]
    pub fn installed_peer_seats(&self) -> Option<&PeerSeats> {
        self.installed_peer_seats.as_ref()
    }

    #[must_use]
    pub fn held_twice(&self, name: &AgentId) -> bool {
        self.agents.contains_key(name)
            && self
                .installed_peer_seats()
                .is_some_and(|list| list.entries.iter().any(|entry| entry.name == *name))
    }

    pub(crate) fn classify_peer_seats(&self, list: &PeerSeats) -> Result<ListUpdate, ApplyError> {
        if self
            .bound_peer()
            .is_some_and(|peer| peer.incarnation == list.incarnation)
        {
            list.classify(self.installed_peer_seats())
        } else {
            Err(ApplyError::PeerSeatsWrongPeer)
        }
    }

    #[must_use]
    pub fn project(&self, id: &ProjectId) -> Option<&Project> {
        self.projects.get(id)
    }
    #[must_use]
    pub fn agent(&self, id: &AgentId) -> Option<&Agent> {
        self.agents.get(id)
    }
    #[must_use]
    pub fn agent_for_pane(&self, pane: &str) -> Option<&Agent> {
        self.agents
            .values()
            .find(|a| a.pane.as_deref() == Some(pane))
    }
    #[must_use]
    pub fn pane_is_released(&self, pane: &str) -> bool {
        self.released_panes.contains_key(pane)
    }
    #[must_use]
    pub fn released_panes(&self) -> &BTreeMap<String, Option<ReleaseServer>> {
        &self.released_panes
    }
    pub(crate) fn rebind_matches(&self, proof: &PaneRebind) -> bool {
        self.released_panes.get(&proof.pane) == Some(&Some(proof.server))
            && self
                .agent(&proof.agent_id)
                .and_then(|agent| agent.pane.as_ref())
                == Some(&proof.pane)
    }
    #[must_use]
    pub fn message(&self, id: &MessageId) -> Option<&Message> {
        self.messages.get(id)
    }
    #[must_use]
    pub fn peer_message(&self, origin: &PeerOrigin) -> Option<&Message> {
        let id = self.peer_messages.get(&(origin.host.clone(), origin.id))?;
        self.message(id)
    }

    /// The retained committed note is the lifetime key, including after reads,
    /// source delivery changes and replay. There is no separate mark to lose.
    #[must_use]
    pub fn has_delivery_notice(&self, notice: &DeliveryNotice) -> bool {
        self.messages()
            .any(|message| message.content.delivery_notice.as_ref() == Some(notice))
    }
    #[must_use]
    pub fn session_summary(&self, id: &SessionId) -> Option<&SessionSummary> {
        self.summaries.get(id)
    }
    /// The latest recorded process of a session.
    #[must_use]
    pub fn session_process(&self, id: &SessionId) -> Option<&SessionProcess> {
        self.processes.get(id)
    }
    pub fn projects(&self) -> impl Iterator<Item = &Project> {
        self.projects.values()
    }
    pub fn agents(&self) -> impl Iterator<Item = &Agent> {
        self.agents.values()
    }
    pub fn messages(&self) -> impl Iterator<Item = &Message> {
        self.messages.values()
    }
    #[must_use]
    pub fn decision(&self, id: &DecisionId) -> Option<&Decision> {
        self.decisions.get(id)
    }
    pub fn decisions(&self) -> impl Iterator<Item = &Decision> {
        self.decisions.values()
    }
    /// Monotone committed assignment history, not current task state or usage.
    #[must_use]
    pub fn task_was_assigned(&self, id: &TaskId) -> bool {
        self.ever_assigned.contains(id)
    }
    /// All addressed messages, including read/failed ones, ordered by sequence.
    #[must_use]
    pub fn inbox(&self, who: &Address) -> Vec<&Message> {
        self.messages().filter(|m| &m.content.to == who).collect()
    }
    fn summaries_for<'a, 'id>(
        &'a self,
        id: &'id AgentId,
    ) -> impl Iterator<Item = &'a SessionSummary> + use<'a, 'id> {
        self.summaries
            .values()
            .filter(move |s| s.agent_id.as_ref() == Some(id))
    }
    fn session_order(a: &SessionSummary, b: &SessionSummary) -> std::cmp::Ordering {
        a.started
            .cmp(&b.started)
            .then_with(|| a.session_id.as_str().cmp(b.session_id.as_str()))
    }
    #[must_use]
    pub fn agent_sessions(&self, id: &AgentId) -> Vec<&SessionSummary> {
        let mut sessions: Vec<_> = self.summaries_for(id).collect();
        sessions.sort_by(|a, b| Self::session_order(a, b));
        sessions
    }
    /// The same last summary as `agent_sessions`, without collecting or sorting.
    #[must_use]
    pub fn latest_agent_session(&self, id: &AgentId) -> Option<&SessionSummary> {
        self.summaries_for(id)
            .max_by(|a, b| Self::session_order(a, b))
    }
    /// Latest reported cost per session, summed once per session. None means no
    /// reported cost, not zero. Overflow follows core Money's saturating sum.
    #[must_use]
    pub fn agent_cost(&self, id: &AgentId) -> Option<Money> {
        self.agent_sessions(id)
            .iter()
            .filter_map(|s| s.cost)
            .reduce(|a, b| a + b)
    }

    pub(crate) fn require_agent(&self, id: &AgentId) -> Result<&Agent, ApplyError> {
        id.validate()?;
        self.agent(id)
            .ok_or_else(|| ApplyError::UnknownAgent(id.clone()))
    }
    pub(crate) fn require_message(&self, id: &MessageId) -> Result<&Message, ApplyError> {
        self.message(id).ok_or(ApplyError::UnknownMessage(*id))
    }
    pub(crate) fn require_decision(&self, id: &DecisionId) -> Result<&Decision, ApplyError> {
        self.decision(id).ok_or(ApplyError::UnknownDecision(*id))
    }
    pub(crate) fn require_project(&self, id: &ProjectId) -> Result<(), ApplyError> {
        self.project(id)
            .map(|_| ())
            .ok_or_else(|| ApplyError::UnknownProject(id.clone()))
    }
    pub(crate) fn validate_address(&self, address: &Address) -> Result<(), ApplyError> {
        if let Address::Agent(id) = address {
            self.require_agent(id)?;
        }
        Ok(())
    }
    pub(crate) fn available_pane(&self, id: &AgentId, pane: &str) -> Result<(), ApplyError> {
        valid_external_id("pane", pane)?;
        if let Some(holder) = self.agent_for_pane(pane).filter(|a| &a.id != id) {
            return Err(ApplyError::PaneOccupied {
                pane: pane.into(),
                holder: holder.id.clone(),
            });
        }
        Ok(())
    }

    /// Validate every reference before mutation, including whole read batches.
    /// Shared with decide so accepted events satisfy the fold's invariants.
    pub(crate) fn validate_event(&self, event: &OrgEvent) -> Result<(), ApplyError> {
        match event {
            OrgEvent::JournalIncarnationSet { .. } => {
                if self.incarnation().is_some() {
                    return Err(ApplyError::DuplicateIncarnation);
                }
            }
            OrgEvent::PeerBound(_) => {
                if self.incarnation().is_none() {
                    return Err(ApplyError::BindWithoutIncarnation);
                }
                if self.bound_peer().is_some() {
                    return Err(ApplyError::DuplicatePeerBind);
                }
            }
            OrgEvent::PeerSeatsInstalled(list) => {
                if self.classify_peer_seats(list)? == ListUpdate::AlreadyHeld {
                    return Err(ApplyError::AlreadyHeldPeerSeats);
                }
            }
            OrgEvent::ProjectRegistered { .. } => {}
            OrgEvent::AgentUpRequested { agent_id, role } => {
                agent_id.validate()?;
                crate::ids::validate_name(&role.name)?;
                self.require_project(&agent_id.project)?;
            }
            OrgEvent::AgentAdopted {
                agent_id,
                pane,
                session_id,
            } => {
                agent_id.validate()?;
                self.require_project(&agent_id.project)?;
                self.available_pane(agent_id, pane)?;
                if let Some(id) = session_id {
                    valid_external_id("session id", id.as_str())?;
                }
            }
            OrgEvent::AgentPaneCreated { agent_id, pane } => {
                self.require_agent(agent_id)?;
                self.available_pane(agent_id, pane)?;
            }
            OrgEvent::AgentSessionBound {
                agent_id,
                session_id,
            } => {
                self.require_agent(agent_id)?;
                valid_external_id("session id", session_id.as_str())?;
            }
            OrgEvent::AgentModelChanged(fact) => {
                self.require_agent(&fact.agent_id)?;
                self.validate_address(&fact.by)?;
                valid_external_id("session id", fact.session_id.as_str())?;
            }
            OrgEvent::AgentSessionLost { agent_id }
            | OrgEvent::AgentEditorReady { agent_id }
            | OrgEvent::AgentRevalidationRequested { agent_id }
            | OrgEvent::AgentClearRequested { agent_id }
            | OrgEvent::AgentStuck { agent_id, .. }
            | OrgEvent::AgentDown { agent_id, .. } => {
                self.require_agent(agent_id)?;
            }
            OrgEvent::PaneServerRetired(_) | OrgEvent::PaneRebindVerified(_) => {}
            OrgEvent::PaneReleased { agent_id, pane, .. } => {
                let agent = self.require_agent(agent_id)?;
                if agent.pane.as_ref() != Some(pane) {
                    return Err(ApplyError::ReleaseUnbound {
                        pane: pane.clone(),
                        agent_id: agent_id.clone(),
                    });
                }
            }
            OrgEvent::MessageSent(content) => {
                self.validate_address(&content.from)?;
                self.validate_address(&content.to)?;
                if let Some(notice) = &content.delivery_notice {
                    let source = self.require_message(&notice.source_message_id)?;
                    let routed = notice.may_route_to_manager()
                        && source.content.delivery_notice.is_none()
                        && matches!(
                            (&content.to, &source.content.to),
                            (Address::Agent(manager), Address::Agent(recipient)) if manager != recipient
                        );
                    if content.from != Address::System
                        || content.kind != MessageKind::Note
                        || (content.to != Address::Owner && !routed)
                    {
                        return Err(ApplyError::InvalidDeliveryNotice(
                            "must be a system note to the owner or an eligible manager",
                        ));
                    }
                    if notice.reason.is_empty() {
                        return Err(ApplyError::InvalidDeliveryNotice(
                            "reason must not be empty",
                        ));
                    }
                }
            }
            OrgEvent::PeerMessageReceived(note) => {
                self.require_agent(&note.to)?;
                if note.origin.id == 0
                    || note.body.trim().is_empty()
                    || self.peer_message(&note.origin).is_some()
                {
                    return Err(ApplyError::InvalidPeerNote);
                }
            }
            OrgEvent::MessageDeliveryAttempted {
                message_id, pane, ..
            } => {
                self.require_message(message_id)?;
                valid_external_id("pane", pane)?;
            }
            OrgEvent::MessageDelivered {
                message_id,
                session_id,
                ..
            } => {
                self.require_message(message_id)?;
                valid_external_id("session id", session_id.as_str())?;
            }
            OrgEvent::MessageDeliveryFailed { message_id, .. } => {
                self.require_message(message_id)?;
            }
            OrgEvent::MessageRead { message_ids } => {
                for id in message_ids {
                    self.require_message(id)?;
                }
            }
            OrgEvent::TaskCreated(fact) => fact.check(self)?,
            OrgEvent::TaskAssigned(fact) => fact.check(self)?,
            OrgEvent::TaskStateChanged(fact) => fact.check(self)?,
            OrgEvent::TaskSubmitted(fact) => fact.check(self)?,
            OrgEvent::TaskReviewStarted(fact) => fact.check(self)?,
            OrgEvent::TaskVerdict(fact) => fact.check(self)?,
            OrgEvent::TaskAttached(fact) => fact.check(self)?,
            OrgEvent::TaskReminded(fact) => fact.check(self)?,
            OrgEvent::TaskFlagged(fact) => fact.check(self)?,
            OrgEvent::TaskCostRecorded(fact) => fact.check(self)?,
            OrgEvent::TaskUsageObserved(fact) => fact.check(self)?,
            OrgEvent::SessionProcess(process) => {
                valid_external_id("session id", process.session_id.as_str())?;
                if process.pid == 0 {
                    return Err(IdError {
                        kind: "pid",
                        value: "0".into(),
                        rule: "must be positive",
                    }
                    .into());
                }
            }
            OrgEvent::SessionSummary(summary) => {
                valid_external_id("session id", summary.session_id.as_str())?;
                if let Some(pane) = &summary.pane {
                    valid_external_id("pane", pane)?;
                }
                if let Some(id) = &summary.agent_id {
                    self.require_agent(id)?;
                }
            }
            OrgEvent::ControlSent(_) | OrgEvent::ControlSpawned(_) | OrgEvent::ControlKilled(_) => {
            }
            OrgEvent::ChannelPosted(post) => {
                if let Some(key) = post.notice {
                    self.require_notice(key)?;
                }
            }
            OrgEvent::ChannelRouted(_)
            | OrgEvent::ChannelSeen(_)
            | OrgEvent::ChannelPostEdited(_)
            | OrgEvent::ChannelPostRemoved(_)
            | OrgEvent::ChannelReacted(_) => {}
            OrgEvent::DecisionRequested(request) => self.validate_address(&request.requester)?,
            OrgEvent::DecisionTakenProvisionally(ProvisionalChoice {
                decision_id, by, ..
            })
            | OrgEvent::DecisionResolved(DecisionResolutionEvent {
                resolution:
                    DecisionResolution {
                        decision_id, by, ..
                    },
                ..
            })
            | OrgEvent::DecisionOverruled(DecisionResolutionEvent {
                resolution:
                    DecisionResolution {
                        decision_id, by, ..
                    },
                ..
            })
            | OrgEvent::DecisionWithdrawn(DecisionWithdrawal {
                decision_id, by, ..
            }) => {
                self.require_decision(decision_id)?;
                self.validate_address(by)?;
            }
            OrgEvent::DecisionExpired { decision_id } => {
                self.require_decision(decision_id)?;
            }
            OrgEvent::OwnerRelaySet(fact) => {
                self.validate_address(&fact.by)?;
                if let Some(id) = &fact.agent {
                    self.require_agent(id)?;
                }
            }
            OrgEvent::OwnerDigestCreated(crate::OwnerDigestCreated { by, .. }) => {
                self.validate_address(by)?
            }
            OrgEvent::OwnerAway(OwnerAway { by, .. }) | OrgEvent::OwnerBack(OwnerBack { by }) => {
                self.validate_address(by)?;
            }
            OrgEvent::AgentSaveRequested {
                agent_id,
                message_id,
            }
            | OrgEvent::AgentSaved {
                agent_id,
                message_id,
            } => {
                self.require_agent(agent_id)?;
                self.require_message(message_id)?;
            }
        }
        if let OrgEvent::DecisionTakenProvisionally(ProvisionalChoice {
            relayed_by: Some(id),
            ..
        }) = event
        {
            self.require_agent(id)?;
        }
        if let OrgEvent::DecisionOverruled(answer) = event {
            let mut seen = BTreeSet::new();
            for id in answer.redo_tasks.iter().flatten() {
                self.require_task(id)?;
                if !seen.insert(id) {
                    return Err(ApplyError::DuplicateTask(id.clone()));
                }
            }
        }
        self.validate_channel_event(event)?;
        Ok(())
    }

    pub(crate) fn invalidate_accepted_result_review(&mut self, id: &TaskId) {
        self.accepted_result_reviews.remove(id);
        if self.task(id).is_some_and(|t| t.kind == TaskKind::Review) {
            self.accepted_result_reviews
                .retain(|_, review| review != id);
        }
    }

    fn track_accepted_result_review(&mut self, event: &OrgEvent) {
        let id = match event {
            OrgEvent::TaskVerdict(fact) => {
                if fact.verdict == TaskVerdict::Accepted
                    && self
                        .task(&fact.task_id)
                        .is_some_and(|t| t.submission == Some(TaskSubmission::Result))
                {
                    // The fix's verdict precedes the review's first acceptance.
                    // Preserve citations of this result; folding clears its submission.
                    if let Some(review) = &fact.review_task {
                        self.accepted_result_reviews
                            .insert(fact.task_id.clone(), review.clone());
                    } else {
                        self.accepted_result_reviews.remove(&fact.task_id);
                    }
                    return;
                }
                &fact.task_id
            }
            OrgEvent::TaskAssigned(fact) => &fact.task_id,
            OrgEvent::TaskStateChanged(fact) => &fact.task_id,
            OrgEvent::TaskSubmitted(fact) => &fact.task_id,
            OrgEvent::TaskReviewStarted(fact) => {
                // Starting a review does not replace the submission it examines.
                self.accepted_result_reviews.remove(&fact.task_id);
                return;
            }
            _ => return,
        };
        self.invalidate_accepted_result_review(id);
    }

    /// Apply committed facts without enforcing today's transition policy.
    /// Any error leaves the aggregate unchanged.
    pub fn apply(
        &mut self,
        seq: u64,
        ts: DateTime<Utc>,
        event: &OrgEvent,
    ) -> Result<(), ApplyError> {
        self.validate_event(event)?;
        // Posts and messages share one id space: `m<seq>`.
        let id_taken = self.messages.contains_key(&MessageId::new(seq))
            || self.channel.posts.contains_key(&MessageId::new(seq));
        if matches!(
            event,
            OrgEvent::ChannelPosted(_) | OrgEvent::PeerMessageReceived(_)
        ) && id_taken
        {
            return Err(ApplyError::DuplicateMessage(MessageId::new(seq)));
        }
        if let OrgEvent::MessageSent(content) = event {
            if id_taken {
                return Err(ApplyError::DuplicateMessage(MessageId::new(seq)));
            }
            if let Some(notice) = &content.delivery_notice {
                if self.has_delivery_notice(notice) {
                    return Err(ApplyError::DuplicateDeliveryNotice(notice.clone()));
                }
            }
        }
        if matches!(event, OrgEvent::DecisionRequested(_))
            && self.decisions.contains_key(&DecisionId::new(seq))
        {
            return Err(ApplyError::DuplicateDecision(DecisionId::new(seq)));
        }
        let reporting = self.report_delta(seq, ts, event);
        self.track_return_event(seq, ts, event);
        self.track_cost_transition(event, ts);
        self.track_redo_transition(event);
        self.track_accepted_result_review(event);
        if let OrgEvent::AgentUpRequested { agent_id, .. }
        | OrgEvent::AgentAdopted { agent_id, .. } = event
        {
            if !self.agents.contains_key(agent_id) {
                self.registrations.insert(seq, agent_id.clone());
            }
        }
        match event {
            OrgEvent::JournalIncarnationSet { incarnation } => {
                self.incarnation = Some(incarnation.clone())
            }
            OrgEvent::PeerBound(peer) => self.bound_peer = Some(peer.clone()),
            OrgEvent::PeerSeatsInstalled(list) => self.installed_peer_seats = Some(list.clone()),
            OrgEvent::ProjectRegistered { project_id, root } => {
                self.projects.insert(
                    project_id.clone(),
                    Project {
                        id: project_id.clone(),
                        root: root.clone(),
                    },
                );
            }
            OrgEvent::AgentUpRequested { agent_id, role } => {
                let mut agent = Agent::new(agent_id.clone(), ts);
                agent.role = Some(role.clone());
                self.agents.insert(agent_id.clone(), agent);
            }
            OrgEvent::AgentAdopted {
                agent_id,
                pane,
                session_id,
            } => {
                let agent = self
                    .agents
                    .entry(agent_id.clone())
                    .or_insert_with(|| Agent::new(agent_id.clone(), ts));
                agent.transition(
                    if session_id.is_some() {
                        AgentStatus::Ready
                    } else {
                        AgentStatus::Starting
                    },
                    ts,
                );
                agent.pane = Some(pane.clone());
                agent.session_id.clone_from(session_id);
                agent.bound_at = session_id.as_ref().map(|_| ts);
                if session_id.is_some() {
                    agent.excluded_session_id = None;
                }
            }
            OrgEvent::AgentPaneCreated { agent_id, pane } => {
                let agent = self.agent_mut(agent_id)?;
                agent.pane = Some(pane.clone());
                agent.updated_at = ts;
            }
            OrgEvent::AgentSessionBound {
                agent_id,
                session_id,
            } => {
                let agent = self.agent_mut(agent_id)?;
                agent.transition(AgentStatus::Ready, ts);
                agent.session_id = Some(session_id.clone());
                agent.bound_at = Some(ts);
                agent.excluded_session_id = None;
            }
            OrgEvent::AgentEditorReady { agent_id } => {
                self.agent_mut(agent_id)?.transition(AgentStatus::Ready, ts);
            }
            OrgEvent::AgentRevalidationRequested { agent_id } => {
                self.agent_mut(agent_id)?
                    .transition(AgentStatus::Starting, ts);
            }
            OrgEvent::AgentSessionLost { agent_id }
            | OrgEvent::AgentClearRequested { agent_id } => {
                let agent = self.agent_mut(agent_id)?;
                agent.transition(
                    if matches!(event, OrgEvent::AgentSessionLost { .. }) {
                        AgentStatus::Starting
                    } else {
                        AgentStatus::Clearing
                    },
                    ts,
                );
                if matches!(event, OrgEvent::AgentClearRequested { .. }) {
                    if let Some(session_id) = agent.session_id.take() {
                        agent.excluded_session_id = Some(session_id);
                    }
                }
                agent.session_id = None;
                agent.bound_at = None;
            }
            OrgEvent::AgentStuck { agent_id, reason }
            | OrgEvent::AgentDown { agent_id, reason } => {
                let agent = self.agent_mut(agent_id)?;
                let down = matches!(event, OrgEvent::AgentDown { .. });
                agent.transition(
                    if down {
                        AgentStatus::Down
                    } else {
                        AgentStatus::Stuck
                    },
                    ts,
                );
                agent.reason = Some(reason.clone());
                if down {
                    agent.pane = None;
                    agent.session_id = None;
                    agent.bound_at = None;
                    agent.excluded_session_id = None;
                }
            }
            OrgEvent::PaneReleased { pane, server, .. } => {
                // A retry is not a rebind. Conflicting or uncertain observations
                // must never make an existing release easier to retire.
                self.released_panes
                    .entry(pane.clone())
                    .and_modify(|previous| {
                        if previous != server {
                            *previous = None;
                        }
                    })
                    .or_insert(*server);
            }
            OrgEvent::PaneServerRetired(server) => {
                self.released_panes
                    .retain(|_, mark| mark.as_ref() != Some(server));
            }
            OrgEvent::PaneRebindVerified(proof) => {
                if self.rebind_matches(proof) {
                    self.released_panes.remove(&proof.pane);
                }
            }
            OrgEvent::MessageSent(content) => {
                let id = MessageId::new(seq);
                let content = content.clone().map_author(MessageAuthor::Local);
                self.messages
                    .insert(id, Message::new(id, ts, content, None));
            }
            OrgEvent::PeerMessageReceived(note) => {
                let id = MessageId::new(seq);
                let content = MessageContent {
                    from: note.origin.author(),
                    to: Address::Agent(note.to.clone()),
                    kind: MessageKind::Note,
                    body: note.body.clone(),
                    attachments: Vec::new(),
                    task: None,
                    delivery_notice: None,
                    post: None,
                };
                self.peer_messages
                    .insert((note.origin.host.clone(), note.origin.id), id);
                self.messages
                    .insert(id, Message::new(id, ts, content, Some(note.origin.clone())));
            }
            OrgEvent::MessageDeliveryAttempted {
                message_id,
                attempt,
                pane,
            } => {
                let message = self.message_mut(message_id)?;
                message.status = DeliveryStatus::Delivering;
                message.last_attempt = Some(DeliveryAttempt {
                    attempt: *attempt,
                    pane: pane.clone(),
                });
                message.last_attempt_at = Some(ts);
            }
            OrgEvent::MessageDelivered {
                message_id,
                session_id,
                confirmation,
            } => {
                let message = self.message_mut(message_id)?;
                message.status = DeliveryStatus::Delivered;
                message.receipt = Some(DeliveryReceipt {
                    session_id: session_id.clone(),
                    confirmation: confirmation.clone(),
                });
                message.delivered_at = Some(ts);
            }
            OrgEvent::MessageDeliveryFailed {
                message_id,
                reason,
                final_failure,
            } => {
                let message = self.message_mut(message_id)?;
                message.status = if *final_failure {
                    DeliveryStatus::Failed
                } else {
                    DeliveryStatus::Queued
                };
                message.failure = Some(reason.clone());
                message.failed_at = Some(ts);
            }
            OrgEvent::MessageRead { message_ids } => {
                // All IDs were checked before any mutation. Repeated IDs/read
                // events preserve the first read timestamp.
                for id in message_ids {
                    if let Some(message) = self.messages.get_mut(id) {
                        message.read_at.get_or_insert(ts);
                    }
                }
            }
            OrgEvent::TaskCreated(fact) => fact.fold(&mut self.tasks, seq, ts)?,
            OrgEvent::TaskAssigned(fact) => {
                self.ever_assigned.insert(fact.task_id.clone());
                fact.fold(self.task_mut(&fact.task_id)?, ts);
            }
            OrgEvent::TaskStateChanged(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskSubmitted(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskReviewStarted(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskVerdict(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskAttached(fact) => fact.fold(self.task_mut(&fact.task_id)?),
            OrgEvent::TaskReminded(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskFlagged(fact) => fact.fold(self.task_mut(&fact.task_id)?, ts),
            OrgEvent::TaskCostRecorded(fact) => fact.fold(self.task_mut(&fact.task_id)?),
            OrgEvent::TaskUsageObserved(fact) => self.apply_usage(fact),
            OrgEvent::SessionSummary(summary) => {
                self.summaries
                    .insert(summary.session_id.clone(), summary.clone());
            }
            OrgEvent::SessionProcess(process) => {
                self.processes
                    .insert(process.session_id.clone(), process.clone());
            }
            OrgEvent::ControlSent(_)
            | OrgEvent::ControlSpawned(_)
            | OrgEvent::ControlKilled(_)
            | OrgEvent::AgentSaveRequested { .. }
            | OrgEvent::AgentSaved { .. }
            | OrgEvent::AgentModelChanged(_)
            | OrgEvent::ChannelPosted(_)
            | OrgEvent::ChannelRouted(_)
            | OrgEvent::ChannelSeen(_)
            | OrgEvent::ChannelPostEdited(_)
            | OrgEvent::ChannelPostRemoved(_)
            | OrgEvent::ChannelReacted(_) => {}
            OrgEvent::DecisionRequested(request) => {
                let id = DecisionId::new(seq);
                self.decisions
                    .insert(id, Decision::new(id, request.clone(), ts));
            }
            OrgEvent::DecisionTakenProvisionally(choice) => {
                let decision = self.decision_mut(&choice.decision_id)?;
                decision.status = DecisionStatus::TakenProvisionally;
                decision.provisional = Some(choice.clone());
                decision.taken_at = Some(ts);
            }
            OrgEvent::DecisionResolved(answer) | OrgEvent::DecisionOverruled(answer) => {
                let resolution = &answer.resolution;
                let decision = self.decision_mut(&resolution.decision_id)?;
                decision.close(
                    if matches!(event, OrgEvent::DecisionResolved(_)) {
                        DecisionStatus::Resolved
                    } else {
                        DecisionStatus::Overruled
                    },
                    ts,
                );
                decision.resolution = Some(resolution.clone());
                if matches!(event, OrgEvent::DecisionOverruled(_)) {
                    self.apply_overrule(seq, ts, answer)?;
                }
            }
            OrgEvent::DecisionExpired { decision_id } => {
                self.decision_mut(decision_id)?
                    .close(DecisionStatus::Expired, ts);
            }
            OrgEvent::DecisionWithdrawn(withdrawal) => {
                let decision = self.decision_mut(&withdrawal.decision_id)?;
                decision.close(DecisionStatus::Withdrawn, ts);
                decision.withdrawal = Some(withdrawal.clone());
            }
            OrgEvent::OwnerAway(fact) => fact.fold(&mut self.owner, ts),
            OrgEvent::OwnerBack(_) => self.owner.away_since = None,
            OrgEvent::OwnerRelaySet(fact) => self.owner.relay.clone_from(&fact.agent),
            OrgEvent::OwnerDigestCreated(fact) => self.apply_digest(seq, fact.back_seq)?,
        }
        self.channel.apply(seq, ts, event);
        self.apply_notices(seq, event);
        self.reports.apply(reporting);
        Ok(())
    }
    fn decision_mut(&mut self, id: &DecisionId) -> Result<&mut Decision, ApplyError> {
        self.decisions
            .get_mut(id)
            .ok_or(ApplyError::UnknownDecision(*id))
    }
    fn agent_mut(&mut self, id: &AgentId) -> Result<&mut Agent, ApplyError> {
        self.agents
            .get_mut(id)
            .ok_or_else(|| ApplyError::UnknownAgent(id.clone()))
    }
    fn message_mut(&mut self, id: &MessageId) -> Result<&mut Message, ApplyError> {
        self.messages
            .get_mut(id)
            .ok_or(ApplyError::UnknownMessage(*id))
    }
}

pub(crate) fn valid_external_id(kind: &'static str, value: &str) -> Result<(), IdError> {
    if value.is_empty() {
        Err(IdError {
            kind,
            value: value.into(),
            rule: "must not be empty",
        })
    } else {
        Ok(())
    }
}
