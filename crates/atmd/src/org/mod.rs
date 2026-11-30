//! Durable organisation state, independent of the live session registry.
//!
//! [`OrgHandle`] is the only organisation writer: callers submit [`OrgCommand`]s,
//! never append the events log themselves. For example, U7 submits
//! `OrgCommand::ControlSent`, `ControlSpawned`, or `ControlKilled` with its audit
//! body and timestamp. A command is decided, appended and applied serially.
//! Dropping a caller does not cancel accepted work; a timeout is not a rollback.
//!
//! Open only after daemonization, with an absolute state directory. Open/replay
//! run on a detached thread with a deadline; unavailable persistence never owns
//! the registry's cancellation token. Do not retry a timed-out open in-process:
//! its filesystem worker may still hold the stream lock. Restart to recover.

mod actor;
pub mod agent_auto_handover;
pub mod agent_context;
pub(crate) mod agent_find;
#[cfg(test)]
pub(crate) mod agent_find_tests;
pub mod agent_handover;
#[cfg(test)]
mod agent_handover_tests;
mod cost;
// Pure decisions shared by the lifecycle flows.
mod agent_flow;
#[cfg(test)]
mod agent_flow_tests;
mod agent_hire;
mod agent_launch;
#[cfg(test)]
mod agent_launch_tests;
mod agent_lifecycle;
mod agent_methods;
mod agent_model;
mod agent_proc;
mod agent_project;
pub(crate) mod agent_screen;
#[cfg(test)]
mod agent_screen_tests;
mod agent_types;
mod agent_unreadable;
pub mod agents;
#[cfg(test)]
mod agents_tests;
pub mod away;
#[cfg(test)]
mod channel_group_tests;
pub(crate) mod channel_methods;
pub(crate) mod channel_post;
#[cfg(test)]
mod channel_post_tests;
pub(crate) mod channel_route;
mod channels;
mod decision_methods;
mod decision_steps;
pub mod decisions;
pub(crate) mod department_directory;
mod intent;
pub mod message_delivery;
#[cfg(test)]
mod message_delivery_gate;
#[cfg(test)]
mod message_delivery_gate_tests;
pub mod message_evidence;
pub mod message_history;
#[cfg(test)]
mod message_history_tests;
mod message_inbox;
mod message_methods;
pub mod message_notify;
#[cfg(test)]
mod message_persistence_tests;
pub(crate) mod message_query;
#[cfg(test)]
mod message_query_tests;
mod message_retract;
mod message_scheduler;
#[cfg(test)]
mod message_seam_tests;
#[cfg(test)]
mod message_service_tests;
pub mod message_types;
pub mod messages;
mod org_tree;
pub(crate) mod org_tree_methods;
mod pane_release;
mod raw;
pub(crate) mod report;
pub(crate) mod reporting_line;
pub mod return_digest;
mod role_directory;
#[cfg(test)]
mod role_directory_tests;
mod session_process;
mod standing_rules;
mod start_line;
#[cfg(test)]
mod start_line_tests;
mod storage;
mod summary;
mod task_budget;
mod task_methods;
pub(crate) mod task_notice_recovery;
pub mod task_reminder;
pub mod tasks;
pub(crate) mod turn_stop;
mod watch;

pub(crate) use watch::message as event_message;
pub use watch::{EventWatch, TailParams};

pub use raw::RawHandle;
pub use summary::SummaryObserver;

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use atm_core::SessionId;
use atm_org::{AgentId, Incarnation, OrgCommand, OrgState, Refusal, Task};
#[cfg(all(target_os = "linux", feature = "peer-directory"))]
use atm_org::{PeerSeats, SeatEntry};
use chrono::{DateTime, Utc};
use tokio::sync::{broadcast, mpsc, oneshot, watch as health_watch};
use tokio_util::sync::CancellationToken;

use crate::eventlog::{Envelope, EventLogError};

const DEADLINE: Duration = Duration::from_secs(5);
const WRITE_DEADLINE: Duration = DEADLINE.saturating_add(Duration::from_secs(1));

/// Persistence and policy failures are distinct. Unavailable includes its cause.
#[derive(Debug, thiserror::Error)]
pub enum OrgServiceError {
    #[error("organisation service unavailable: {0}")]
    Unavailable(String),
    /// This append wrote nothing at the verified final head. Earlier appends
    /// of a multi-event command may still have committed.
    #[error(
        "organisation service unavailable: {}",
        EventLogError::SequenceExhausted
    )]
    JournalExhausted,
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("organisation request timed out; accepted work may still complete")]
    Timeout,
    #[error("invalid log.tail parameters: {0}")]
    InvalidParams(String),
    #[error("event at sequence {0} exceeds the log.tail byte budget")]
    Oversized(u64),
}

type Health = Result<u64, String>;

/// Private atomic task receipt; the before-image belongs to the deciding actor.
#[derive(Debug)]
struct TaskCommit {
    events: Vec<Envelope>,
    before: Option<Task>,
}

#[cfg(all(target_os = "linux", feature = "peer-directory"))]
type PeerSeat = (atm_org::AgentId, Option<atm_org::PeerOrigin>);

pub(crate) type InstalledPeerVersion = (Incarnation, u64);

#[cfg(all(target_os = "linux", feature = "peer-directory"))]
pub(crate) struct PeerDiagnostic {
    pub(crate) names: Vec<AgentId>,
    pub(crate) installed: Option<InstalledPeerVersion>,
}

/// Only what legacy and dialog admission need from a bound pane.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PaneAdmission {
    pub(crate) clearing_agent: Option<AgentId>,
    pub(crate) excluded_session_id: Option<SessionId>,
}

pub(crate) type PaneAdmissions = HashMap<String, PaneAdmission>;

type RecipientRead = Result<(Option<agents::RecipientFacts>, u64), OrgServiceError>;

type SaveWrite = Result<Option<Vec<Envelope>>, OrgServiceError>;

enum Request {
    QueueSave(
        Box<atm_org::MessageContent>,
        SessionId,
        oneshot::Sender<SaveWrite>,
    ),
    Execute {
        command: Box<OrgCommand>,
        now: DateTime<Utc>,
        caller_pane: Option<String>,
        stamp_notices: bool,
        reply: oneshot::Sender<Result<TaskCommit, OrgServiceError>>,
    },
    Snapshot(oneshot::Sender<OrgState>),
    RouteEntries(oneshot::Sender<agents::RouteEntries>),
    FindRegistration(
        AgentId,
        agent_find::FindCoverage,
        oneshot::Sender<agent_find::FindStatus>,
    ),
    AccountingAck(oneshot::Sender<()>),
    HealthyFence(oneshot::Sender<bool>),
    NoticeBatch {
        after: Option<atm_org::NoticeKey>,
        limit: usize,
        reply: oneshot::Sender<Vec<task_notice_recovery::Entry>>,
    },
    ReleaseServers(oneshot::Sender<std::collections::BTreeSet<atm_org::ReleaseServer>>),
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    PeerDiagnostic(usize, oneshot::Sender<PeerDiagnostic>),
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    OwnPeerSeats(usize, oneshot::Sender<Vec<SeatEntry>>),
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    PeerHello(oneshot::Sender<(Option<Incarnation>, Option<PeerSeats>)>),
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    PeerSeat(
        String,
        Option<atm_org::MessageId>,
        oneshot::Sender<Option<PeerSeat>>,
    ),
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    ReceivePeer(
        atm_org::PeerMessage,
        oneshot::Sender<Result<Option<atm_org::MessageId>, OrgServiceError>>,
    ),
    SnapshotAt(oneshot::Sender<Result<(OrgState, u64), OrgServiceError>>),
    RecipientAt(AgentId, oneshot::Sender<RecipientRead>),
    PaneAdmissions(oneshot::Sender<PaneAdmissions>),
    ReportSnapshot(oneshot::Sender<(u64, OrgState)>),
}

/// Cloneable actor handle. The high-water mark includes skipped unknown events
/// during replay, and only acknowledged AND applied events during this run.
#[derive(Clone, Debug)]
pub struct OrgHandle {
    requests: mpsc::Sender<Request>,
    health: health_watch::Receiver<Health>,
    committed: broadcast::Sender<Arc<Envelope>>,
    reads: Option<watch::ReadAccess>,
}

impl OrgHandle {
    /// An explicitly disabled service, useful before startup or for legacy tests.
    pub fn disabled(reason: impl Into<String>) -> Self {
        let (requests, _) = mpsc::channel(1);
        let (_, health) = health_watch::channel(Err(reason.into()));
        let (committed, _) = broadcast::channel(1024);
        Self {
            requests,
            health,
            committed,
            reads: None,
        }
    }

    /// Opens/replays once; an error becomes an unavailable service, not a daemon
    /// startup error. The caller must not retry a hung filesystem operation.
    pub async fn open(state_dir: PathBuf, cancel: CancellationToken) -> Self {
        let ready = match storage::open(state_dir.clone()).await {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(%error, "Organisation persistence disabled");
                return Self::disabled(error);
            }
        };
        let reader = match storage::Reader::start_with_sequence(state_dir, ready.sequence) {
            Ok(reader) => reader,
            Err(error) => return Self::disabled(error),
        };
        let reads = Some(watch::ReadAccess {
            reader,
            notice_attempts: Default::default(),
        });
        let (committed, _) = broadcast::channel(1024);
        let (requests, receive) = mpsc::channel(64);
        let (health, status) = health_watch::channel(Ok(ready.seq));
        tokio::spawn(actor::run(
            ready.state,
            receive,
            health,
            committed.clone(),
            cancel,
            move |envelope| {
                let log = ready.log.clone();
                async move { log.append(envelope.ts, &envelope.kind, envelope.body).await }
            },
        ));
        Self {
            requests,
            health: status,
            committed,
            reads,
        }
    }

    /// Latest committed cursor, or the reason this service cannot be used.
    pub fn status(&self) -> Result<u64, OrgServiceError> {
        self.health
            .borrow()
            .clone()
            .map_err(OrgServiceError::Unavailable)
    }

    fn submit(&self, request: Request) -> Result<(), OrgServiceError> {
        self.status()?;
        self.requests
            .try_send(request)
            .map_err(|error| OrgServiceError::Unavailable(format!("organisation queue: {error}")))
    }

    /// Runs decide → append → apply on the sole writer. No-op decisions return
    /// an empty list. Multi-event commands can commit a prefix before failing;
    /// never blindly retry on timeout or an unavailable writer.
    pub async fn execute(
        &self,
        command: OrgCommand,
        now: DateTime<Utc>,
    ) -> Result<Vec<Envelope>, OrgServiceError> {
        self.execute_command(command, now, None).await
    }

    pub(super) async fn execute_command(
        &self,
        command: OrgCommand,
        now: DateTime<Utc>,
        caller_pane: Option<String>,
    ) -> Result<Vec<Envelope>, OrgServiceError> {
        tokio::time::timeout(
            WRITE_DEADLINE,
            self.execute_receipt(command, now, caller_pane, false),
        )
        .await
        .map_err(|_| OrgServiceError::Timeout)?
        .map(|commit| commit.events)
    }

    pub(super) async fn execute_as(
        &self,
        command: OrgCommand,
        now: DateTime<Utc>,
        caller: &crate::server::methods::CallContext,
    ) -> Result<Vec<Envelope>, OrgServiceError> {
        self.execute_command(command, now, caller.from_pane.as_ref().map(|p| p.0.clone()))
            .await
    }

    // Test shorthand for writing a task without a client caller.
    #[cfg(test)]
    async fn execute_task(
        &self,
        command: atm_org::TaskCommand,
        now: DateTime<Utc>,
    ) -> Result<TaskCommit, OrgServiceError> {
        self.execute_receipt(OrgCommand::Task(command), now, None, false)
            .await
    }

    async fn execute_receipt(
        &self,
        command: OrgCommand,
        now: DateTime<Utc>,
        caller_pane: Option<String>,
        stamp_notices: bool,
    ) -> Result<TaskCommit, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::Execute {
            command: Box::new(command),
            now,
            caller_pane,
            stamp_notices,
            reply,
        })?;
        // The actor retains the command if this waiting future is dropped.
        response.await.map_err(|_| self.closed_error())?
    }

    /// A read-only copy, not a safe place to decide later mutations. Submit the
    /// command itself to execute so its decision uses the actor's current state.
    pub async fn snapshot(&self) -> Result<OrgState, OrgServiceError> {
        self.request_reply(Request::Snapshot).await
    }

    async fn route_entries(&self) -> Result<agents::RouteEntries, OrgServiceError> {
        self.request_reply(Request::RouteEntries).await
    }

    pub(crate) async fn find_registration(
        &self,
        name: AgentId,
        coverage: agent_find::FindCoverage,
    ) -> Result<agent_find::FindStatus, OrgServiceError> {
        self.request_reply(|reply| Request::FindRegistration(name, coverage, reply))
            .await
    }

    /// Wait for earlier writer turns without reading their state or outcomes.
    async fn accounting_ack(&self) -> Result<(), OrgServiceError> {
        self.request_reply(Request::AccountingAck).await
    }

    async fn request_reply<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<T>) -> Request,
    ) -> Result<T, OrgServiceError> {
        self.request_reply_within(DEADLINE, request).await
    }

    async fn request_reply_within<T>(
        &self,
        timeout: Duration,
        request: impl FnOnce(oneshot::Sender<T>) -> Request,
    ) -> Result<T, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(request(reply))?;
        tokio::time::timeout(timeout, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())
    }

    async fn release_servers(
        &self,
    ) -> Result<std::collections::BTreeSet<atm_org::ReleaseServer>, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::ReleaseServers(reply))?;
        tokio::time::timeout(DEADLINE, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())
    }

    /// Ordered cache comparison and bounded local rows, not a fold clone.
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn peer_diagnostic(
        &self,
        limit: usize,
    ) -> Result<PeerDiagnostic, OrgServiceError> {
        self.request_reply(|reply| Request::PeerDiagnostic(limit, reply))
            .await
    }

    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn own_peer_seats(
        &self,
        limit: usize,
    ) -> Result<Vec<SeatEntry>, OrgServiceError> {
        self.request_reply(|reply| Request::OwnPeerSeats(limit, reply))
            .await
    }

    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn peer_hello(
        &self,
    ) -> Result<(Option<Incarnation>, Option<PeerSeats>), OrgServiceError> {
        self.request_reply(Request::PeerHello).await
    }

    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn peer_seat(
        &self,
        pane: String,
        message: Option<atm_org::MessageId>,
    ) -> Result<Option<PeerSeat>, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::PeerSeat(pane, message, reply))?;
        tokio::time::timeout(DEADLINE, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())
    }

    /// The writer retains an admitted receive across a cancelled peer round.
    /// None is a definitive refusal, never an unavailable commit outcome.
    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn receive_peer(
        &self,
        note: atm_org::PeerMessage,
    ) -> Result<Option<atm_org::MessageId>, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::ReceivePeer(note, reply))?;
        response.await.map_err(|_| self.closed_error())?
    }

    /// The fold and its replay/commit high-water captured in one actor turn.
    pub(crate) async fn snapshot_at(&self) -> Result<(OrgState, u64), OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::SnapshotAt(reply))?;
        tokio::time::timeout(DEADLINE, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())?
    }

    /// A recipient's durable facts and their matching replay/commit cursor.
    async fn recipient_at(&self, agent: &AgentId) -> RecipientRead {
        self.request_reply(|reply| Request::RecipientAt(agent.clone(), reply))
            .await?
    }

    /// Read current pane admission facts without cloning the durable fold.
    pub(crate) async fn pane_admissions(&self) -> Result<PaneAdmissions, OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::PaneAdmissions(reply))?;
        tokio::time::timeout(DEADLINE, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())
    }

    // Report cursor and projection must be copied in the same actor turn.
    async fn report_snapshot(&self) -> Result<(u64, OrgState), OrgServiceError> {
        let (reply, response) = oneshot::channel();
        self.submit(Request::ReportSnapshot(reply))?;
        tokio::time::timeout(DEADLINE, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| self.closed_error())
    }

    fn closed_error(&self) -> OrgServiceError {
        self.status()
            .err()
            .unwrap_or_else(|| OrgServiceError::Unavailable("organisation actor stopped".into()))
    }
}
