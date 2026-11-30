//! Task RPC facade over the sole organisation writer.
//!
//! Task mutation, each notification post and its wake are separate appends,
//! not a transaction. A finite worker retains responsibility when its RPC
//! waiter times out or disappears, including a late organisation receipt. The
//! actor's bounded FIFO and five-second appends finish that wait or close its
//! reply. Wake repair fills rows for committed posts, but a crash or failure
//! before composing and posting a notice still leaves that audience without
//! one. Replay never reconstructs notices from task facts alone. Inspect the
//! task and inbox before resending after an unconfirmed enqueue.
//!
//! Known limit (crrv-B L1): the actor receipt owns only the before-image;
//! composition reads a later snapshot. An A→B→A cycle can suppress A's loss
//! notice, and independent workers can enqueue B's old brief after B's loss
//! notice (or A's loss notice after A's new brief). A private post-state alone
//! would not serialize fanout; ordered notification delivery needs its own design.
//! Verdict answers retain current-state coalescing, not exact-at-verdict routing.
//!
//! Known limit (carry-back): if the original task is reopened after the worker's
//! snapshot check but before enqueue, the creator can receive one outdated
//! informational Note about that acceptance. The Note asks the creator to
//! re-check current state and does not change the task.
//!
//! Delivery itself belongs exclusively to the existing confirmed-message runtime.

use super::{
    channel_post::post_task_notice,
    message_inbox::caller_address,
    message_methods::validate_send,
    messages::{MessageError, SendParams},
    reporting_line::ReportingFiles,
    task_notice_recovery::NoticeTiming,
    OrgHandle, OrgServiceError,
};
use crate::server::methods::{CallContext, MethodError};
use atm_org::{
    Address, AgentId, MessageContent, MessageId, MessageKind, NoticeKey, OrgEvent, OrgState,
    OwedNotice, Task, TaskActor, TaskCommand, TaskCost, TaskFileKind, TaskId, TaskKind, TaskState,
    TaskSubmission, TaskVerdict,
};
use atm_protocol::ResponseError;
use serde::{Deserialize, Serialize};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

#[cfg(test)]
#[path = "task_worker_tests.rs"]
mod tests;

pub(crate) use super::task_methods::register_task_methods_with_reporting;
pub use super::task_methods::{
    register_task_methods, AssignParams, AttachParams, CarryBackParams, CreateParams, GetParams,
    ListParams, ReviewParams, SetStateParams, SubmitParams, VerdictParams,
};

pub(super) const PAGE_BYTES: usize = 512 * 1024;
const MUTATION_BUDGET: Duration = Duration::from_secs(6);
const READ_BUDGET: Duration = Duration::from_secs(8);

#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    #[error("invalid task parameters: {0}")]
    InvalidParams(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Refused(String),
    #[error("task service unavailable: {0}")]
    Unavailable(String),
    #[error("task request timed out; accepted work may complete; inspect tasks and inbox before retrying")]
    Timeout,
    #[error("task operation failed: {0}")]
    Internal(String),
    #[error(transparent)]
    Organisation(#[from] OrgServiceError),
    #[error(transparent)]
    Message(#[from] MessageError),
    #[error("{source}; inspect tasks {task_id} and {review_task}: the verdict may have committed only a prefix")]
    Verdict {
        task_id: TaskId,
        review_task: TaskId,
        source: Box<OrgServiceError>,
    },
}

/// A shared list/entry-point subset, not another field-for-field Task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummary {
    pub task_id: TaskId,
    pub title: String,
    pub kind: TaskKind,
    pub state: TaskState,
    pub agent_id: Option<AgentId>,
    pub reason: Option<String>,
}

#[must_use]
pub fn summarize(task: &Task) -> TaskSummary {
    TaskSummary {
        task_id: task.id.clone(),
        title: task.title.clone(),
        kind: task.kind,
        state: task.state,
        agent_id: task.agent_id.clone(),
        reason: task.reason.clone(),
    }
}

#[must_use]
pub fn is_open(task: &Task) -> bool {
    !matches!(task.state, TaskState::Accepted | TaskState::Cancelled)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Notification {
    Queued { message_id: MessageId },
    Unconfirmed { error: ResponseError },
}
#[derive(Debug, Serialize, Deserialize)]
pub struct MutationResult {
    pub task_id: TaskId,
    pub changed: bool,
    pub notification: Option<Notification>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct ListResult {
    pub tasks: Vec<TaskSummary>,
    pub next_after: Option<TaskId>,
}
#[derive(Debug, Serialize)]
pub struct GetResult {
    pub task: Task,
    /// Running observed totals, or the frozen accepted record.
    pub usage: TaskCost,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_status: Option<atm_org::budget::BudgetStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notices: Option<OwedNoticeView>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NoticeOnlyGetResult {
    pub task_id: TaskId,
    pub notices: OwedNoticeView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeCursor {
    Start,
    After(NoticeKey),
}

impl Serialize for NoticeCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Start => serializer.serialize_str("start"),
            Self::After(key) => key.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for NoticeCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(word) if word == "start" => Ok(Self::Start),
            serde_json::Value::Object(_) => serde_json::from_value(value)
                .map(Self::After)
                .map_err(serde::de::Error::custom),
            _ => Err(serde::de::Error::custom(
                "expected \"start\" or {fact,slot}",
            )),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OwedNoticeView {
    pub owed: usize,
    pub rows: Vec<OwedNoticeRow>,
    pub omitted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_after: Option<NoticeCursor>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OwedNoticeRow {
    pub fact: u64,
    pub slot: u64,
    pub task: TaskId,
    pub to: Address,
    pub purpose: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tried: Option<NoticeAttempt>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeAttempt {
    Refused(String),
    Failed(String),
}

/// Canonical task sequence; legacy free-text message references are not task IDs.
pub fn sequence(id: &TaskId) -> Result<u64, TaskError> {
    atm_org::task_seq(id).ok_or_else(|| {
        let text = id.to_string();
        TaskError::InvalidParams(format!(
            "{text:?}: expected t followed by canonical u64 decimal"
        ))
    })
}

fn task<'a>(state: &'a OrgState, id: &TaskId) -> Result<&'a Task, TaskError> {
    state
        .task(id)
        .ok_or_else(|| TaskError::NotFound(format!("unknown task {id}")))
}

fn unique_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    paths.fold(Vec::new(), |mut out, path| {
        if !out.iter().any(|p| p == path) {
            out.push(path.to_owned());
        }
        out
    })
}

/// Pure composition from an already committed task event and supplied state.
/// A later restart-recoverable bridge can reuse this without changing delivery.
pub fn notification(
    event: &OrgEvent,
    state: &OrgState,
) -> Result<Option<MessageContent>, TaskError> {
    primary_notice(event, &|id| state.task(id))
}

fn found<'a>(
    read: &impl Fn(&TaskId) -> Option<&'a Task>,
    id: &TaskId,
) -> Result<&'a Task, TaskError> {
    read(id).ok_or_else(|| TaskError::NotFound(format!("unknown task {id}")))
}

#[derive(Clone, Copy)]
struct Recipe {
    purpose: &'static str,
    change: Option<&'static str>,
    state: Option<TaskState>,
}

fn primary_notice<'a>(
    event: &OrgEvent,
    read: &impl Fn(&TaskId) -> Option<&'a Task>,
) -> Result<Option<MessageContent>, TaskError> {
    let (id, from, to, kind, body, attachments) = match event {
        OrgEvent::TaskAssigned(assigned) => {
            let t = found(read, &assigned.task_id)?;
            let files = unique_paths(
                t.files
                    .iter()
                    .filter(|f| f.kind == TaskFileKind::Brief)
                    .map(|f| f.path.as_str()),
            );
            let instruction = if files.is_empty() {
                "No brief file is attached; inspect the task before starting."
            } else {
                "Read the attached brief files before starting."
            };
            (
                t.id.clone(),
                assigned.by.clone(),
                Address::Agent(assigned.agent_id.clone()),
                MessageKind::Brief,
                format!(
                    "Task {} assigned: {}\nInspect the task: atm task get {}\n{instruction}",
                    t.id, t.title, t.id
                ),
                files,
            )
        }
        OrgEvent::TaskSubmitted(submitted) => {
            let t = found(read, &submitted.task_id)?;
            let files = unique_paths(submitted.files.iter().map(|f| f.path.as_str()));
            let what = match submitted.what {
                TaskSubmission::Plan => "plan",
                TaskSubmission::Result => "result",
                TaskSubmission::Unknown => "unknown",
            };
            let instruction = if files.is_empty() {
                "No submission file is attached."
            } else {
                "Read the attached submission files before giving a verdict."
            };
            let mut body = format!("Task {} submitted ({what}): {}\nSubmitted by {}; inspect the task: atm task get {}\n{instruction}", t.id, t.title, submitted.by, t.id);
            let to = if t.creator == Address::System {
                body.push_str("\nCreator is system; report routed to owner.");
                Address::Owner
            } else {
                t.creator.clone()
            };
            (
                t.id.clone(),
                submitted.by.clone(),
                to,
                MessageKind::Report,
                body,
                files,
            )
        }
        OrgEvent::TaskVerdict(verdict) => {
            let t = found(read, &verdict.task_id)?;
            // Coalesce against current state, not an exact-at-verdict snapshot:
            // a later same-state/reassignment cycle cannot be distinguished here.
            let what = match (verdict.verdict, t.state) {
                (TaskVerdict::Accepted, TaskState::Working) => "accepted",
                (TaskVerdict::ChangesRequested, TaskState::ChangesRequested) => "changes_requested",
                _ => return Ok(None),
            };
            let agent = t.agent_id.as_ref().ok_or_else(|| {
                TaskError::Internal(format!("task {} has no assignee for verdict answer", t.id))
            })?;
            let mut body = format!("Task {} verdict recorded: {what}.\nRe-read the current task and verdict note before acting: atm task get {}\nResume only as its current state and approved brief allow.", t.id, t.id);
            if let Some(review) = &verdict.review_task {
                body.push_str(&format!("\nReview evidence: atm task get {review}"));
            }
            (
                t.id.clone(),
                verdict.by.clone(),
                Address::Agent(agent.clone()),
                MessageKind::Answer,
                body,
                Vec::new(),
            )
        }
        _ => return Ok(None),
    };
    // A late verdict snapshot can name the verdict giver as the new holder.
    if from == to && matches!(&from, Address::Agent(_)) {
        return Ok(None);
    }
    Ok(Some(MessageContent {
        delivery_notice: None,
        from,
        to,
        kind,
        body,
        attachments,
        task: Some(id),
        post: None,
    }))
}

fn notice(id: &TaskId, by: &Address, to: Address, change: &str) -> MessageContent {
    MessageContent {
        delivery_notice: None,
        from: by.clone(),
        to,
        kind: MessageKind::Note,
        body: format!("Task {id} changed: {change}.\nInspect current state and assignee: atm task get {id}\nDo not continue obsolete work or resume/clear on this note alone."),
        attachments: Vec::new(),
        task: Some(id.clone()),
        post: None,
    }
}

/// Invalidate only an actual lost binding; the identity snapshot is not evidence.
fn transition_notices<'a>(
    event: &OrgEvent,
    before: Option<&Task>,
    read: &impl Fn(&TaskId) -> Option<&'a Task>,
) -> Result<Vec<(MessageContent, Recipe)>, TaskError> {
    let (id, by, change) = match event {
        OrgEvent::TaskAssigned(e) => (&e.task_id, &e.by, "assigned"),
        OrgEvent::TaskStateChanged(e) => match e.state {
            TaskState::Open => (&e.task_id, &e.by, "open"),
            TaskState::Cancelled => (&e.task_id, &e.by, "cancelled"),
            TaskState::Working => (&e.task_id, &e.by, "submission_withdrawn"),
            _ => return Ok(Vec::new()),
        },
        OrgEvent::TaskVerdict(e) => (&e.task_id, &e.by, "review_superseded"),
        _ => return Ok(Vec::new()),
    };
    let before = before
        .ok_or_else(|| TaskError::Internal(format!("task {id} missing mutation before-image")))?;
    let now = found(read, id)?;
    let mut notes = Vec::new();
    let transition = |purpose| Recipe {
        purpose,
        change: Some(change),
        state: None,
    };
    let revoked = matches!(change, "assigned" | "open" | "cancelled")
        && before.agent_id.as_ref().is_some_and(|old| {
            if change == "cancelled" {
                now.state == TaskState::Cancelled
            } else {
                now.agent_id.as_ref() != Some(old)
            }
        });
    if revoked {
        if let Some(old) = &before.agent_id {
            notes.push((
                notice(id, by, Address::Agent(old.clone()), change),
                transition("lost"),
            ));
        }
    }
    let withdrawn = change == "submission_withdrawn"
        && before.state == TaskState::Submitted
        && now.state == TaskState::Working
        && now.agent_id == before.agent_id;
    if withdrawn && now.agent_id.is_none() {
        return Err(TaskError::Internal(format!(
            "task {id} has no assignee for withdrawal"
        )));
    }
    if revoked || withdrawn {
        let creator = if before.creator == Address::System {
            Address::Owner
        } else {
            before.creator.clone()
        };
        notes.push((notice(id, by, creator, change), transition("changed")));
    }
    if before.state == TaskState::InReview {
        let review_id = before
            .review_task
            .as_ref()
            .ok_or_else(|| TaskError::Internal(format!("task {id} missing prior review link")))?;
        if now.review_task.as_ref() != Some(review_id) {
            let review = found(read, review_id)?;
            if review.kind == TaskKind::Review
                && review.judges.as_ref() == Some(id)
                && matches!(
                    review.state,
                    TaskState::Assigned
                        | TaskState::Working
                        | TaskState::Waiting
                        | TaskState::Blocked
                        | TaskState::ChangesRequested
                )
            {
                if let Some(agent) = &review.agent_id {
                    let mut note =
                        notice(id, by, Address::Agent(agent.clone()), "review_superseded");
                    note.body.push_str(&format!("\nReview task: atm task get {review_id}; re-check the judged task above before continuing."));
                    note.task = Some(review_id.clone());
                    notes.push((
                        note,
                        Recipe {
                            purpose: "review_superseded",
                            change: None,
                            state: None,
                        },
                    ));
                }
            }
        }
    }
    notes.retain(|(n, _)| &n.to != by);
    Ok(notes)
}

fn carry_back_notice(
    verdict: &atm_org::TaskVerdictGiven,
    fix: &TaskId,
    review: &TaskId,
    task: &Task,
    at: chrono::DateTime<chrono::Utc>,
) -> Option<MessageContent> {
    if task.state != TaskState::Accepted || task.changed_at != at || task.reason != verdict.note {
        return None;
    }
    let to = match &task.creator {
        Address::System => Address::Owner,
        creator => creator.clone(),
    };
    (to != verdict.by).then(|| MessageContent {
        delivery_notice: None,
        from: verdict.by.clone(),
        to,
        kind: MessageKind::Note,
        body: format!("Task {id} accepted via fix {fix} (review {review}).\nInspect the recorded reason: atm task get {id}\nRe-check current state before acting; this note does not request a resume.", id = task.id),
        attachments: Vec::new(),
        task: Some(task.id.clone()),
        post: None,
    })
}

fn compose_notices<'a>(
    event: &OrgEvent,
    before: Option<&Task>,
    read: &impl Fn(&TaskId) -> Option<&'a Task>,
) -> Result<Vec<(MessageContent, Recipe)>, TaskError> {
    let mut contents: Vec<_> = primary_notice(event, read)?
        .into_iter()
        .filter_map(|content| {
            let (purpose, state) = match event {
                OrgEvent::TaskAssigned(_) => ("brief", None),
                OrgEvent::TaskSubmitted(_) => ("report", None),
                OrgEvent::TaskVerdict(e) => ("answer", read(&e.task_id).map(|t| t.state)),
                _ => return None,
            };
            Some((
                content,
                Recipe {
                    purpose,
                    state,
                    change: None,
                },
            ))
        })
        .collect();
    for (note, recipe) in transition_notices(event, before, read)? {
        if !contents
            .iter()
            .any(|(c, _)| c.to == note.to && c.task == note.task)
        {
            contents.push((note, recipe));
        }
    }
    Ok(contents)
}

fn notifications(
    event: &OrgEvent,
    before: Option<&Task>,
    state: &OrgState,
) -> Result<Vec<MessageContent>, TaskError> {
    Ok(compose_notices(event, before, &|id| state.task(id))?
        .into_iter()
        .map(|(content, _)| content)
        .collect())
}

fn slots(event: &mut OrgEvent) -> Option<&mut Vec<OwedNotice>> {
    match event {
        OrgEvent::TaskAssigned(e) => Some(&mut e.owes),
        OrgEvent::TaskSubmitted(e) => Some(&mut e.owes),
        OrgEvent::TaskVerdict(e) => Some(&mut e.owes),
        OrgEvent::TaskStateChanged(e) => Some(&mut e.owes),
        _ => None,
    }
}

const STAMP_BYTES: usize = 256 * 1024;

#[cfg(test)]
tokio::task_local! {
    // One optional stamp failure, scoped to the test writer future.
    static FAIL_NEXT_NOTICE_STAMP: std::cell::Cell<bool>;
}

pub(super) fn stamp_notice_slots(
    state: &OrgState,
    event: &mut OrgEvent,
    before: Option<&Task>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(usize, &'static str, usize)>, TaskError> {
    #[cfg(test)]
    if FAIL_NEXT_NOTICE_STAMP
        .try_with(std::cell::Cell::take)
        .unwrap_or(false)
    {
        return Err(TaskError::Internal("injected notice stamp failure".into()));
    }
    let Some(after) = state
        .task_notice_after(event, now)
        .map_err(|e| TaskError::Internal(e.to_string()))?
    else {
        return Ok(Vec::new());
    };
    let composed = compose_notices(event, before, &|id| after.task(id))?;
    if composed.is_empty() {
        return Ok(Vec::new());
    }
    let mut size = serde_json::to_vec(&event.to_body())
        .map_err(|_| TaskError::Internal("encoding task notice stamp".into()))?
        .len();
    let mut stamped = Vec::new();
    let mut skipped = Vec::new();
    for (ordinal, (content, recipe)) in composed.into_iter().enumerate() {
        let task = content
            .task
            .ok_or_else(|| TaskError::Internal("task notice missing linked task".into()))?;
        let slot = OwedNotice {
            to: content.to,
            purpose: recipe.purpose.into(),
            kind: content.kind,
            body: content.body,
            attachments: content.attachments,
            task,
            state: recipe.state,
            change: recipe.change.map(str::to_owned),
            prior: (recipe.purpose == "changed" && recipe.change != Some("cancelled"))
                .then(|| before.and_then(|task| task.agent_id.clone()))
                .flatten(),
        };
        let bytes = serde_json::to_vec(&slot)
            .map_err(|_| TaskError::Internal("encoding task notice slot".into()))?
            .len();
        // Empty owes is omitted; the first slot adds the field name and array
        // delimiters, later slots add just a comma.
        let next = size
            + bytes
            + if stamped.is_empty() {
                b",\"owes\":[]".len()
            } else {
                1
            };
        if next > STAMP_BYTES {
            skipped.push((ordinal, recipe.purpose, next));
        } else {
            size = next;
            stamped.push(slot);
        }
    }
    if let Some(owes) = slots(event) {
        *owes = stamped;
    }
    Ok(skipped)
}

fn matching_slot(event: &OrgEvent, fact: u64, content: &MessageContent) -> Option<NoticeKey> {
    let (by, owes) = match event {
        OrgEvent::TaskAssigned(e) => (&e.by, &e.owes),
        OrgEvent::TaskSubmitted(e) => (&e.by, &e.owes),
        OrgEvent::TaskVerdict(e) => (&e.by, &e.owes),
        OrgEvent::TaskStateChanged(e) => (&e.by, &e.owes),
        _ => return None,
    };
    if by != &content.from {
        return None;
    }
    let slot = owes.iter().position(|slot| {
        slot.to == content.to
            && slot.kind == content.kind
            && Some(&slot.task) == content.task.as_ref()
    })?;
    Some(NoticeKey {
        fact,
        slot: u64::try_from(slot).ok()?,
    })
}

#[derive(Debug, Clone, Default)]
pub(super) struct NoticeAttempts(
    Arc<std::sync::Mutex<std::collections::BTreeMap<NoticeKey, NoticeFailure>>>,
);

#[derive(Debug, Clone)]
struct NoticeFailure {
    refused: bool,
    reason: String,
}

pub(super) fn record_notice_failure(
    org: &OrgHandle,
    key: NoticeKey,
    phase: &'static str,
    error: &TaskError,
) {
    // Only render schema and policy diagnostics that cannot include the
    // notice's body or attachments. Do not echo writer/filesystem errors.
    let (refused, mut reason) = match error {
        TaskError::Message(MessageError::InvalidParams(reason)) => (true, reason.clone()),
        TaskError::Organisation(OrgServiceError::Refused(atm_org::Refusal::Channel(reason))) => {
            (true, reason.to_string())
        }
        TaskError::Organisation(OrgServiceError::Refused(_)) => {
            (true, "organisation refused notice".into())
        }
        TaskError::Organisation(OrgServiceError::JournalExhausted) => {
            (false, "journal exhausted".into())
        }
        TaskError::Internal(reason) if reason == "untrusted task notice recipe" => {
            (false, reason.clone())
        }
        TaskError::Timeout | TaskError::Organisation(OrgServiceError::Timeout) => {
            (false, "notice attempt timed out".into())
        }
        _ => (false, "notice attempt not confirmed".into()),
    };
    if reason.len() > 1024 {
        let end = (0..=1024)
            .rev()
            .find(|&index| reason.is_char_boundary(index))
            .unwrap_or(0);
        reason.truncate(end);
    }
    let Some(reads) = &org.reads else { return };
    let Ok(mut previous) = reads.notice_attempts.0.lock() else {
        return;
    };
    let failure = NoticeFailure { refused, reason };
    match previous.entry(key) {
        std::collections::btree_map::Entry::Vacant(only) => {
            tracing::warn!(fact = key.fact, slot = key.slot, phase, refused = failure.refused, reason = %failure.reason, "Task notice attempt failed");
            only.insert(failure);
        }
        std::collections::btree_map::Entry::Occupied(mut prior) => {
            prior.insert(failure);
        }
    }
}

async fn enqueue(
    org: OrgHandle,
    content: MessageContent,
    key: Option<NoticeKey>,
) -> Result<MessageId, TaskError> {
    send_notice(&org, content, key, &mut NoticeTiming(None)).await
}

pub(super) async fn send_notice(
    org: &OrgHandle,
    content: MessageContent,
    key: Option<NoticeKey>,
    timing: &mut NoticeTiming<'_>,
) -> Result<MessageId, TaskError> {
    let mut phase = "validate";
    let result = async {
        validate_send(&SendParams {
            to: content.to.clone(),
            kind: content.kind,
            body: content.body.clone(),
            attachments: content.attachments.clone(),
            task: content.task.clone(),
        })?;
        post_task_notice(org, content, key, chrono::Utc::now(), &mut phase, timing).await
    }
    .await;
    if let (Some(key), Err(error)) = (key, &result) {
        record_notice_failure(org, key, phase, error);
    }
    result
}

pub(super) fn target(command: &TaskCommand) -> Option<TaskId> {
    match command {
        TaskCommand::Create(_) => None,
        TaskCommand::Assign { task_id, .. }
        | TaskCommand::SetState { task_id, .. }
        | TaskCommand::Submit { task_id, .. }
        | TaskCommand::StartReview { task_id, .. }
        | TaskCommand::Verdict { task_id, .. }
        | TaskCommand::CarryBack { task_id, .. }
        | TaskCommand::Attach { task_id, .. }
        | TaskCommand::Reminded { task_id, .. }
        | TaskCommand::Flagged { task_id, .. }
        | TaskCommand::RecordCost { task_id, .. } => Some(task_id.clone()),
    }
}

async fn qualify_manager(
    command: &mut TaskCommand,
    state: OrgState,
    files: &ReportingFiles,
) -> Result<(), TaskError> {
    let carry_back = matches!(&*command, TaskCommand::CarryBack { .. });
    let (id, by) = match command {
        TaskCommand::Assign { task_id, by, .. }
        | TaskCommand::StartReview { task_id, by, .. }
        | TaskCommand::Verdict { task_id, by, .. }
        | TaskCommand::CarryBack { task_id, by, .. }
        | TaskCommand::SetState {
            task_id,
            by,
            state: TaskState::Open | TaskState::Cancelled,
            ..
        } => (task_id, by),
        _ => return Ok(()),
    };
    let Address::Agent(caller) = &by.who else {
        return Ok(());
    };
    let task = task(&state, id)?;
    if !carry_back && by.who == task.creator {
        return Ok(());
    }
    let Some(assignee) = task.agent_id.clone().filter(|id| id != caller) else {
        return Ok(());
    };
    by.manager_of = files.manager_of(state, caller.clone(), assignee).await?;
    Ok(())
}

async fn execute_mutation<F, E, EF>(
    org: OrgHandle,
    caller: CallContext,
    files: ReportingFiles,
    make: F,
    mut send: E,
) -> Result<MutationResult, TaskError>
where
    F: FnOnce(TaskActor) -> TaskCommand,
    E: FnMut(MessageContent, Option<NoticeKey>) -> EF,
    EF: Future<Output = Result<MessageId, TaskError>>,
{
    let state = org.snapshot().await?;
    let who = caller_address(&state, &caller)?;
    let mut command = make(TaskActor {
        who,
        manager_of: None,
    });
    qualify_manager(&mut command, state, &files).await?;
    let id = target(&command);
    let (review, carry_back) = match &command {
        TaskCommand::Verdict { review_task, .. } => (review_task.clone(), None),
        TaskCommand::CarryBack {
            fix_task,
            review_task,
            ..
        } => (None, Some((fix_task.clone(), review_task.clone()))),
        _ => (None, None),
    };
    // The retained worker owns this wait after its RPC timeout.
    let commit = org
        .execute_receipt(
            atm_org::OrgCommand::Task(command),
            chrono::Utc::now(),
            caller.from_pane.map(|p| p.0),
            carry_back.is_none(),
        )
        .await
        .map_err(|source| match (&id, review, &source) {
            (
                Some(task_id),
                Some(review_task),
                OrgServiceError::Timeout
                | OrgServiceError::Unavailable(_)
                | OrgServiceError::JournalExhausted,
            ) => TaskError::Verdict {
                task_id: task_id.clone(),
                review_task,
                source: Box::new(source),
            },
            _ => TaskError::Organisation(source),
        })?;
    let events = commit.events;
    let task_id = match id {
        Some(id) => id,
        None => events
            .first()
            .ok_or_else(|| TaskError::Internal("task create committed no event".into()))
            .and_then(|e| {
                format!("t{}", e.seq)
                    .parse()
                    .map_err(|e: atm_org::IdError| TaskError::Internal(e.to_string()))
            })?,
    };
    let mut result = MutationResult {
        task_id,
        changed: !events.is_empty(),
        notification: None,
    };
    if let Some(envelope) = events.first().filter(|e| {
        matches!(
            e.kind.as_str(),
            "task.assigned" | "task.submitted" | "task.verdict" | "task.state_changed"
        )
    }) {
        let composed = async {
            let event = OrgEvent::from_parts(&envelope.kind, &envelope.body)
                .map_err(|e| TaskError::Internal(e.to_string()))?
                .ok_or_else(|| {
                    TaskError::Internal("committed task event was not recognized".into())
                })?;
            let state = org.snapshot().await?;
            if let (Some((fix, review)), OrgEvent::TaskVerdict(verdict)) = (&carry_back, &event) {
                let t = task(&state, &verdict.task_id)?;
                return Ok::<_, TaskError>(
                    carry_back_notice(verdict, fix, review, t, envelope.ts)
                        .into_iter()
                        .map(|content| (content, None))
                        .collect(),
                );
            }
            Ok(notifications(&event, commit.before.as_ref(), &state)?
                .into_iter()
                .map(|content| {
                    let key = matching_slot(&event, envelope.seq, &content);
                    (content, key)
                })
                .collect::<Vec<_>>())
        }
        .await;
        let sent = match composed {
            Err(error) => Err(MethodError::from(error).0),
            Ok(contents) => {
                let mut queued = Vec::new();
                let mut failures = Vec::new();
                let mut first_error = None;
                for (content, key) in contents {
                    let audience = format!(
                        "{} ({})",
                        content.to,
                        content
                            .task
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_default()
                    );
                    match send(content, key).await {
                        Ok(id) => queued.push(id),
                        Err(error) => {
                            let error = MethodError::from(error).0;
                            failures.push(format!("{audience}: {}", error.message));
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
                if let Some(mut error) = first_error {
                    error.message = format!(
                        "{}; failed audiences: {}; known queued message IDs: {}",
                        error.message,
                        failures.join(", "),
                        queued
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    Err(error)
                } else {
                    Ok(queued.into_iter().next())
                }
            }
        };
        result.notification = match sent {
            Ok(Some(message_id)) => Some(Notification::Queued { message_id }),
            Ok(None) => None,
            Err(error) => {
                let kind = match envelope.kind.as_str() {
                    "task.assigned" => "brief",
                    "task.submitted" => "report",
                    "task.verdict" if carry_back.is_none() => "answer",
                    _ => "note",
                };
                let mut error = error;
                error.message = format!("task {} committed; automatic {kind} enqueue was not confirmed: {}; inspect the task and inbox before resending", result.task_id, error.message);
                Some(Notification::Unconfirmed { error })
            }
        };
    }
    Ok(result)
}

/// Clones share one bounded worker pool; no task projection or second writer.
#[derive(Debug, Clone)]
pub struct TaskHandle {
    org: OrgHandle,
    files: ReportingFiles,
    workers: Arc<Semaphore>,
}
impl TaskHandle {
    #[must_use]
    pub fn new(org: OrgHandle) -> Self {
        Self {
            org,
            files: ReportingFiles::default(),
            workers: Arc::new(Semaphore::new(64)),
        }
    }

    pub(crate) fn with_reporting_files(mut self, files: ReportingFiles) -> Self {
        self.files = files;
        self
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, TaskError>> + Send + 'static,
    ) -> Result<T, TaskError> {
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| TaskError::Unavailable("mutation workers are busy".into()))?;
        // The worker, not its RPC waiter, retains both the permit and the finite
        // mutation/enqueue chain. Dropping a JoinHandle does not abort that work.
        let worker = tokio::spawn(async move {
            let _permit = permit;
            work.await
        });
        tokio::time::timeout(MUTATION_BUDGET, worker)
            .await
            .map_err(|_| TaskError::Timeout)?
            .map_err(|e| TaskError::Internal(format!("mutation worker: {e}")))?
    }

    pub(super) async fn mutate(
        &self,
        caller: CallContext,
        make: impl FnOnce(TaskActor) -> TaskCommand + Send + 'static,
    ) -> Result<MutationResult, TaskError> {
        let org = self.org.clone();
        let sender = org.clone();
        self.run(execute_mutation(
            org,
            caller,
            self.files.clone(),
            make,
            move |content, key| enqueue(sender.clone(), content, key),
        ))
        .await
    }

    pub(super) async fn list(
        &self,
        caller: CallContext,
        params: ListParams,
    ) -> Result<ListResult, TaskError> {
        tokio::time::timeout(READ_BUDGET, async {
            let state = self.org.snapshot().await?;
            caller_address(&state, &caller)?;
            list(&state, &params)
        })
        .await
        .map_err(|_| TaskError::Timeout)?
    }
    pub(super) async fn get(
        &self,
        caller: CallContext,
        params: GetParams,
    ) -> Result<serde_json::Value, TaskError> {
        tokio::time::timeout(READ_BUDGET, async {
            let state = self.org.snapshot().await?;
            caller_address(&state, &caller)?;
            let attempts = self
                .org
                .reads
                .as_ref()
                .map(|access| &access.notice_attempts);
            get(
                &state,
                &params.task_id,
                params.notices_after,
                attempts,
                chrono::Utc::now(),
            )
        })
        .await
        .map_err(|_| TaskError::Timeout)?
    }
}

fn get(
    state: &OrgState,
    id: &TaskId,
    cursor: Option<NoticeCursor>,
    attempts: Option<&NoticeAttempts>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<serde_json::Value, TaskError> {
    let task = task(state, id)?;
    let encoded =
        |value| serde_json::to_value(value).map_err(|e| TaskError::Internal(e.to_string()));
    if let Some(cursor) = cursor {
        let after = match cursor {
            NoticeCursor::Start => None,
            NoticeCursor::After(key) => Some(key),
        };
        let base = encoded_size(&serde_json::json!({"task_id":id}))?;
        let notices = notice_page(state, id, after, attempts, base)?
            .filter(|page| page.omitted == 0 || !page.rows.is_empty())
            .ok_or_else(|| TaskError::Refused("a task notice row does not fit the page".into()))?;
        return serde_json::to_value(NoticeOnlyGetResult {
            task_id: id.clone(),
            notices,
        })
        .map_err(|e| TaskError::Internal(e.to_string()));
    }
    let usage = state
        .task_cost(id, now)
        .ok_or_else(|| TaskError::Internal("known task has no usage projection".into()))?;
    let mut result = GetResult {
        task: task.clone(),
        budget_status: atm_org::budget::budget_status(state, task, &usage, now),
        usage,
        notices: None,
    };
    let base = encoded_size(&result)?;
    if base > PAGE_BYTES {
        bounded(&result)?;
    }
    result.notices = notice_page(state, id, None, attempts, base)?.filter(|page| page.owed > 0);
    encoded(result)
}

fn notice_page(
    state: &OrgState,
    id: &TaskId,
    after: Option<NoticeKey>,
    attempts: Option<&NoticeAttempts>,
    base: usize,
) -> Result<Option<OwedNoticeView>, TaskError> {
    let owed = state.owed_notices(Some(id), None).count();
    let remaining = after.map_or(owed, |key| state.owed_notices(Some(id), Some(key)).count());
    let mut view = OwedNoticeView {
        owed,
        rows: Vec::new(),
        omitted: remaining,
        next_after: (remaining > 0).then_some(NoticeCursor::Start),
    };
    let field = b",\"notices\":".len();
    if base + field + encoded_size(&view)? > PAGE_BYTES {
        return Ok(None);
    }
    let diagnostics = attempts.and_then(|attempts| attempts.0.lock().ok());
    // Measure exact JSON: serialize each row once and update the small view
    // metadata separately, without repeatedly encoding the task or old rows.
    let mut row_bytes = 0;
    for (key, task, _, slot, _) in state.owed_notices(Some(id), after).take(100) {
        let purpose_end = clip_utf8(&slot.purpose, 256);
        let purpose = slot
            .purpose
            .get(..purpose_end)
            .unwrap_or_default()
            .to_owned();
        let tried = diagnostics
            .as_ref()
            .and_then(|attempts| attempts.get(&key))
            .map(|attempt| {
                if attempt.refused {
                    NoticeAttempt::Refused(attempt.reason.clone())
                } else {
                    NoticeAttempt::Failed(attempt.reason.clone())
                }
            });
        let row = OwedNoticeRow {
            fact: key.fact,
            slot: key.slot,
            task: task.clone(),
            to: slot.to.clone(),
            purpose,
            tried,
        };
        let bytes = encoded_size(&row)? + usize::from(!view.rows.is_empty());
        let omitted = view.omitted.saturating_sub(1);
        let next_after = (omitted > 0).then_some(NoticeCursor::After(key));
        let metadata = OwedNoticeView {
            owed,
            rows: Vec::new(),
            omitted,
            next_after,
        };
        if base + field + encoded_size(&metadata)? + row_bytes + bytes > PAGE_BYTES {
            break;
        }
        row_bytes += bytes;
        view.rows.push(row);
        view.omitted = omitted;
        view.next_after = next_after;
    }
    Ok(Some(view))
}

fn clip_utf8(text: &str, limit: usize) -> usize {
    (0..=limit.min(text.len()))
        .rev()
        .find(|&index| text.is_char_boundary(index))
        .unwrap_or(0)
}

fn encoded_size(value: &impl Serialize) -> Result<usize, TaskError> {
    serde_json::to_vec(value)
        .map(|v| v.len())
        .map_err(|e| TaskError::Internal(e.to_string()))
}
fn bounded(value: &impl Serialize) -> Result<(), TaskError> {
    if encoded_size(value)? > PAGE_BYTES {
        return Err(TaskError::Refused(format!(
            "task result exceeds {PAGE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn list(state: &OrgState, p: &ListParams) -> Result<ListResult, TaskError> {
    if let Some(id) = &p.project_id {
        if state.project(id).is_none() {
            return Err(TaskError::NotFound(format!("unknown project {id}")));
        }
    }
    for id in p.agent_id.iter().chain(p.creator.iter().filter_map(|a| {
        if let Address::Agent(id) = a {
            Some(id)
        } else {
            None
        }
    })) {
        if state.agent(id).is_none() {
            return Err(TaskError::NotFound(format!("unknown agent {id}")));
        }
    }
    if let Some(parent) = &p.parent {
        task(state, parent)?;
    }
    let after = p.after.as_ref().map(sequence).transpose()?;
    let mut wanted = state
        .tasks()
        .filter(|t| {
            after.is_none_or(|after| sequence(&t.id).is_ok_and(|seq| seq > after))
                && p.project_id
                    .as_ref()
                    .is_none_or(|id| t.project(t.agent_id.as_ref()) == Some(id))
                && p.agent_id
                    .as_ref()
                    .is_none_or(|id| t.agent_id.as_ref() == Some(id))
                && p.creator.as_ref().is_none_or(|who| &t.creator == who)
                && p.state.is_none_or(|s| t.state == s)
                && p.kind.is_none_or(|k| t.kind == k)
                && p.parent
                    .as_ref()
                    .is_none_or(|id| t.parent.as_ref() == Some(id))
                && (!p.open_only || is_open(t))
        })
        .peekable();
    let mut result = ListResult {
        tasks: Vec::new(),
        next_after: None,
    };
    while let Some(t) = wanted.next() {
        result.tasks.push(summarize(t));
        result.next_after = wanted.peek().map(|_| t.id.clone());
        if encoded_size(&result)? > PAGE_BYTES {
            result.tasks.pop();
            result.next_after = Some(
                result
                    .tasks
                    .last()
                    .ok_or_else(|| {
                        TaskError::Refused(format!(
                            "task {} exceeds {PAGE_BYTES}-byte list page",
                            t.id
                        ))
                    })?
                    .task_id
                    .clone(),
            );
            break;
        }
        if result.tasks.len() >= usize::from(p.limit) {
            break;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod sequence_tests {
    use super::{sequence, TaskError};
    use atm_org::TaskId;

    // Break caught: the RPC wrapper rejects a canonical boundary sequence.
    #[test]
    fn accepts_canonical_task_sequences() {
        for (text, seq) in [("t0", 0), ("t18446744073709551615", u64::MAX)] {
            let id: TaskId = text.parse().unwrap();
            assert_eq!(sequence(&id).unwrap(), seq);
        }
    }

    // Break caught: shared parsing leaks a different error kind, wording or
    // escaping at the daemon boundary.
    #[test]
    fn retains_invalid_task_diagnostics() {
        for (text, expected) in [
            (
                "unit-7",
                "invalid task parameters: \"unit-7\": expected t followed by canonical u64 decimal",
            ),
            (
                "t01",
                "invalid task parameters: \"t01\": expected t followed by canonical u64 decimal",
            ),
            (
                "t+1",
                "invalid task parameters: \"t+1\": expected t followed by canonical u64 decimal",
            ),
            (
                "t18446744073709551616",
                "invalid task parameters: \"t18446744073709551616\": expected t followed by canonical u64 decimal",
            ),
            (
                "t1\n",
                "invalid task parameters: \"t1\\n\": expected t followed by canonical u64 decimal",
            ),
        ] {
            let id: TaskId = text.parse().unwrap();
            let error = sequence(&id).unwrap_err();
            assert!(matches!(error, TaskError::InvalidParams(_)), "{text:?}");
            assert_eq!(error.to_string(), expected);
        }
    }
}
