//! atm-protocol: request and response types, one JSON object per line.

use atm_core::id::{AgentId, MessageId, SeatName, ValidId};
use atm_core::message::Message;
use atm_core::sandbox::SandboxConfig;
use atm_core::schedule::When;
use atm_core::seat::{deserialize_voice, ListEntry, SeatView};
use atm_core::step::Step;
use atm_core::{address::Address, harness::TurnUsage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// One request line from `atm` to `atmd`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Request {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// One reply line: the request's id and exactly one of `result` or `error`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Response {
    pub id: String,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    Result(serde_json::Value),
    Error(WireError),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WireError {
    pub code: String,
    pub message: String,
}

impl WireError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> WireError {
        WireError {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Error codes, as in the old ATM's `atm-protocol::error_code`.
pub mod code {
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    pub const INVALID_PARAMS: &str = "invalid_params";
    pub const NOT_FOUND: &str = "not_found";
    pub const CONFLICT: &str = "conflict";
    pub const REFUSED: &str = "refused";
    pub const FILE_NOT_NAMED: &str = "file_not_named";
    pub const FILE_OUTSIDE_FOLDERS: &str = "file_outside_folders";
    /// `status` is refused because the caller is a scheduled check. The CLI can use `list` instead.
    pub const CHECK_STATUS_REFUSED: &str = "check_status_refused";
    /// A paired install's sealed reply when its owner has switched the link off.
    pub const PEER_OFF: &str = "off";
    /// The door could not check the caller; nothing was stored.
    pub const CALLER_CHECK_FAILED: &str = "caller_check_failed";
    pub const ALREADY_TAKEN: &str = "already_taken";
    pub const TIMEOUT: &str = "timeout";
    pub const INTERNAL: &str = "internal";
}

/// Parameters of `start`. Only `dir` is required; the client fills it with its current folder. With `seat`, the
/// seat's defaults fill what the caller did not set: `dir_explicit` and `manage_explicit` say what it did.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StartParams {
    pub id: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub dir: PathBuf,
    #[serde(default)]
    pub wrapper: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub seat: Option<String>,
    /// `dir` was asked for, not just the client's current folder.
    #[serde(default)]
    pub dir_explicit: bool,
    /// A person named --auth-dir (not a file or a scheduled start).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auth_explicit: bool,
    /// `manage` as asked for; `None`: not asked.
    #[serde(default)]
    pub manage_explicit: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StartResult {
    pub id: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unboxed: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StopParams {
    pub id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StopResult {
    pub id: String,
    pub was_running: bool,
    /// The seat's live schedules: it will be started for the next one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<StopSchedules>,
}

/// Parameters of `restart`. With no id an agent requests its own restart.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RestartParams {
    pub id: Option<String>,
}

/// The restart was accepted; the new run has not necessarily started yet.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RestartResult {
    pub id: String,
}

/// The result of `version`: what the running `atmd` was built from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct VersionResult {
    pub version: String,
    /// The full commit id the build named. Absent when the build named none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Local messaging health. Only aggregates leave the daemon, never incident details.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub zone: String,
    pub days: Vec<HealthDay>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HealthDay {
    /// Civil date (YYYY-MM-DD) in the report's zone.
    pub date: String,
    pub double_answers: usize,
    pub held_deliveries: usize,
    pub unnoticed_stops: usize,
}

/// Parameters of `update.install`: the owner has `atmd` install one commit of main.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct UpdateInstallParams {
    /// The full id of the commit the owner approved: forty lowercase hex digits, never a branch or a short id.
    pub commit: String,
    /// Agents and people who are sent the outcome with its reason and log path. The owner is always told.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify: Vec<String>,
    /// Install only if the commit is, at this moment, the head of main and is not what is live: what a page
    /// that showed the head asks for, so a tap on a page that has gone stale installs nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub head: bool,
}

/// Reply to `update.status`: what is live, whether an updater is at work, and how the last update ended.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateStatus {
    /// The version and commit of the daemon that answers, as `version` gives them.
    pub version: String,
    pub commit: Option<String>,
    /// The update an updater is working on now.
    pub running: Option<UpdateRunning>,
    /// The last update that ended, or that died before it could.
    pub last: Option<UpdateEnded>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateRunning {
    pub commit: String,
    /// The step it is at: `snapshot`, `fetch`, `checks`, `build`, `keep`, `swap`, `restart`, `health`,
    /// `rollback`.
    pub step: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateEnded {
    pub commit: String,
    /// The attempt's identity, absent for outcomes written by older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The owner's one line: `atm 0.9.0 (0123456789ab) live`, `rolled back`, `not installed` or
    /// `update interrupted`.
    pub line: String,
    /// Why it did not go live.
    pub reason: Option<String>,
    pub log: String,
    /// The outcome file's modification time, in milliseconds since 1970, or zero if not known. Reporting or
    /// restoring the file can change it without a new attempt; use `run_id` for identity.
    #[serde(default)]
    pub at: u64,
}

/// Reply to `update.candidate`: the head of main in the owner's checkout, as `atmd` itself has just fetched it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateCandidate {
    #[serde(flatten)]
    pub status: UpdateStatus,
    /// The head of main. Absent while an updater is at work: nothing is fetched then.
    pub head: Option<UpdateHead>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UpdateHead {
    /// The full id of the commit.
    pub commit: String,
    /// The first line of its message, as the commit itself holds it.
    pub subject: String,
    /// How many commits it is after the live one. Absent when the two cannot be compared: the daemon does not
    /// say what it was built from, or that commit is not behind this one on main.
    pub ahead: Option<u64>,
}

/// The update was started. Its outcome arrives later as a message.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct UpdateStarted {
    pub commit: String,
    /// The systemd user unit the updater runs in.
    pub unit: String,
    /// The file the updater writes its steps to.
    pub log: String,
}

/// A row returned by `usage`: one subscription window, or an explanation instead.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct UsageRow {
    pub harness: String,
    /// A login folder, shortened to `~/` under the daemon's home.
    pub login: Option<String>,
    pub window: Option<String>,
    pub used_percent: Option<f64>,
    /// Reset time in Unix seconds.
    pub resets_at: Option<i64>,
    pub binding: bool,
    pub error: Option<String>,
}

/// The name given to `channel.start`, `channel.stop` or `channel.show`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ChannelParams {
    pub name: ValidId,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ChannelState {
    Running,
    Restarting { seconds: u64 },
    Stopping,
    Stopped,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ChannelEntry {
    pub name: ValidId,
    #[serde(flatten)]
    pub state: ChannelState,
    pub last_line: Option<String>,
}

/// An optional restriction on a channel's ATM requests.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelScope {
    SpeaksForOwner,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ChannelView {
    #[serde(flatten)]
    pub entry: ChannelEntry,
    pub command: PathBuf,
    pub args: Vec<String>,
    /// The listed people a scoped channel may speak as. With neither this nor `scope`, it acts as the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub people: Option<Vec<ValidId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ChannelScope>,
    pub log: PathBuf,
    pub tail: Vec<String>,
}

/// What `atm stop` says about a seat's live schedules.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StopSchedules {
    /// How many are live.
    pub count: usize,
    /// When the next is due, in milliseconds since the Unix epoch, and its zone.
    pub next: u64,
    pub tz: String,
}

/// How `schedule.add` is told when, as typed: the daemon reads it, in the zone given or its machine's.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WhenText {
    /// Once, at a date and time: `2026-12-04 19:00`, `19:00`, or an instant with its offset.
    At(String),
    /// Once, after a delay: `2m`, `1h30m`.
    In(String),
    /// Repeating at a fixed interval, counted from when it was set.
    Every(String),
    /// Repeating by a five-field cron expression.
    Cron(String),
}

/// Parameters of `schedule.add`. A person names the seat; a seat names none and adds for itself. `for_` (an
/// address): a seat must give it; a person who leaves it out is the one it is for.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScheduleAddParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<String>,
    pub when: WhenText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    pub text: String,
    /// Run this shell command in the seat's check box before the occasion fires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Send the text instead of waking the seat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub say: bool,
}

/// A schedule as the daemon holds it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ScheduleView {
    /// `s3`.
    pub id: String,
    /// The seat it wakes or sends from.
    pub seat: String,
    /// Who its messages go to.
    #[serde(rename = "for")]
    pub for_: Address,
    /// Who set it, stamped by the daemon.
    pub set_by: Address,
    pub when: When,
    /// The zone `when` is read and shown in.
    pub tz: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default)]
    pub say: bool,
    #[serde(default)]
    pub paused: bool,
    /// The next occasion not yet fired; `None` for a one-off that has fired.
    pub next: Option<u64>,
    /// The latest occasion that came due: open while it is being fired, closed once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<Occurrence>,
    /// `when` in plain words, without the zone: `every day 07:00`.
    pub words: String,
}

/// One occasion of a schedule: when it came due, and where it has got to. It belongs to its schedule, not to a run
/// of the seat, so it outlives one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Occurrence {
    pub due: u64,
    /// Its `for` was told the seat was busy: once an occurrence, whatever its tries.
    #[serde(default)]
    pub told: bool,
    pub status: Status,
    /// The harness's dollar estimate for the try that closed this occurrence, if it reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// One try at an occurrence, once its message is stored.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Try {
    /// 1 for the first try, 2 and 3 for the retries.
    pub number: u32,
    /// The stored message that gives it to the seat.
    pub message: atm_core::id::MessageId,
}

/// Where an occurrence has got to. The first five are open, the rest closed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Status {
    /// Come due: waiting for its plain-command check to finish.
    Checking,
    /// Come due: try `number`'s message is not stored yet.
    Due { number: u32 },
    /// Stored, and waiting for its seat to take it.
    Waiting {
        #[serde(rename = "try")]
        attempt: Try,
    },
    /// Taken by its seat at `taken`: its turn is running.
    InHand {
        #[serde(rename = "try")]
        attempt: Try,
        taken: u64,
    },
    /// That try failed: the next begins at `at`.
    ToRetry {
        #[serde(rename = "try")]
        attempt: Try,
        at: u64,
        /// How long after `due` the failed try was taken, 0 if it never was: an end before the next try is
        /// this late.
        #[serde(default)]
        late_ms: u64,
    },
    /// Its turn ended with an answer, or the schedule sent its text without a turn. `late_ms`, here and below:
    /// how long after `due` the turn running when it ended had begun (between tries, the failed try's), 0 if none
    /// was running.
    Done { late_ms: u64 },
    /// Its check exited successfully with no standard output; it did not fire.
    Quiet,
    /// Its last try failed, for this reason.
    Failed { why: String, late_ms: u64 },
    /// Someone stopped its seat.
    Stopped { late_ms: u64 },
    /// Someone interrupted its turn.
    Interrupted { late_ms: u64 },
}

impl Status {
    /// Not yet ended.
    pub fn open(&self) -> bool {
        matches!(
            self,
            Status::Checking
                | Status::Due { .. }
                | Status::Waiting { .. }
                | Status::InHand { .. }
                | Status::ToRetry { .. }
        )
    }

    /// The try under way or just failed, once its message is stored.
    pub fn attempt(&self) -> Option<&Try> {
        match self {
            Status::Waiting { attempt }
            | Status::InHand { attempt, .. }
            | Status::ToRetry { attempt, .. } => Some(attempt),
            _ => None,
        }
    }

    /// The try given to its seat: waiting or in hand.
    pub fn with_seat(&self) -> Option<&Try> {
        match self {
            Status::Waiting { attempt } | Status::InHand { attempt, .. } => Some(attempt),
            _ => None,
        }
    }
}

/// Parameters of `schedule.list`: one seat's, or every one the caller may see.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ScheduleList {
    pub schedules: Vec<ScheduleView>,
}

/// Parameters of `schedule.rm`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRmParams {
    pub id: String,
}

/// Parameters of `schedule.pause` and `schedule.resume`: a schedule's id, or a seat for all of its schedules.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScheduleTargetParams {
    pub target: String,
}

/// Reply to `schedule.pause`: the schedules it paused.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Paused {
    pub paused: Vec<String>,
}

/// Reply to `schedule.resume`: what it resumed, and the one-offs it fired late because their time passed while
/// paused.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Resumed {
    pub resumed: Vec<String>,
    pub fired: Vec<String>,
}

/// A person's reach, optional IANA time zone and assistant. An empty reach denotes the owner,
/// whose reach is unrestricted. Also the parameters of `person.add`: omitted settings are kept.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PersonEntry {
    pub name: ValidId,
    pub reach: Vec<AgentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<ValidId>,
}

/// An entry in `person.list`. Reach is omitted for agent callers; an empty reach in
/// the owner's view marks their own entry, whose reach is unrestricted.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PersonListEntry {
    pub name: ValidId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<Vec<AgentId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<ValidId>,
}

impl From<PersonEntry> for PersonListEntry {
    fn from(entry: PersonEntry) -> Self {
        Self {
            name: entry.name,
            reach: Some(entry.reach),
            tz: entry.tz,
            assistant: entry.assistant,
        }
    }
}

/// Parameters of `person.tz`. `None` clears the person's time zone.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PersonTzParams {
    pub name: ValidId,
    pub tz: Option<String>,
}

/// Parameters of `person.assistant`. `None` clears the person's assistant.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PersonAssistantParams {
    pub name: ValidId,
    pub assistant: Option<ValidId>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PersonRemoveParams {
    pub name: ValidId,
}

/// Parameters of `send`: exactly one of `to`, `reply_to` and `edits`. A reply goes to the other party;
/// an edit replaces a still-undelivered message. `blocker` is urgency only; `wait` says whether a send waits.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SendParams {
    /// With `send.as`, the listed person whose message the owner is relaying.
    #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
    pub as_: Option<String>,
    /// Original send time in milliseconds since the Unix epoch. From a person only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The id of the caller's outgoing message that this replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<String>,
    pub body: String,
    #[serde(default)]
    pub blocker: bool,
    #[serde(default)]
    pub wait: bool,
    /// Deliver with the recipient's next turn, without waking it or asking for a reply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fyi: bool,
    /// Pictures to go with the message. From a person only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<SendImage>,
    /// Absolute paths of other attachments. Use `send.attach`, never `send`, so old daemons fail closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

impl SendParams {
    /// One-line refusal shared by the CLI and daemon, which also accepts direct wire requests.
    pub fn fyi_conflict(&self) -> Option<&'static str> {
        if !self.fyi {
            None
        } else if self.blocker || self.wait {
            Some("--fyi cannot wait or interrupt; drop --fyi to use --blocker or --wait")
        } else if self.reply_to.is_some() {
            Some("--fyi cannot use --reply-to; give a NAME instead or drop --fyi to reply")
        } else if self.edits.is_some() {
            Some("--edits keeps the original delivery mode; edit without --fyi")
        } else if self.to.as_ref().is_some_and(|to| to.starts_with('@')) {
            Some("--fyi is only for agents; send to a person without --fyi")
        } else if atm_core::message::slash_line(&self.body).is_some() {
            Some("--fyi cannot send a bare slash command; drop --fyi to run the command")
        } else {
            None
        }
    }
}

/// A picture to go with a `send`: a file the daemon reads and keeps its own copy of. Named by its path, not
/// carried in the request: a wire line is at most `MAX_LINE` bytes.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SendImage {
    /// The N of its `[Image #N]` label in the body.
    pub number: u32,
    /// The file, by its full path.
    pub path: String,
}

/// The first reply line of `send`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Sent {
    pub id: atm_core::id::MessageId,
    pub to: String,
    pub waiting: bool,
    /// The outbound queue is held for the reason given here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<String>,
}

/// The second reply line of a waiting `send`. `None`: no answer yet.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Answer {
    pub reply: Option<Message>,
}

/// Parameters of `quiet`. `None` turns quiet off.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct QuietParams {
    pub for_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct QuietResult {
    pub until: Option<u64>,
}

/// Parameters of `history`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HistoryParams {
    #[serde(default)]
    pub with: Vec<String>,
    pub last: Option<usize>,
    /// Every matching message stored after this one, instead of the latest `last`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<MessageId>,
    #[serde(default)]
    pub follow: bool,
}

/// One reply line of `history`: `{"message":{..}}` or `{"end":true}`.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
// `End` is sent once per reply: a boxed `Message` would save nothing worth the change of shape.
#[allow(clippy::large_enum_variant)]
pub enum HistoryLine {
    Message(Message),
    End(bool),
}

/// Parameters of `history.image`: a stored message and the positive number of its picture.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HistoryImageParams {
    pub id: MessageId,
    pub number: u32,
}

/// `history.image` replies once with `image`, then with successive `chunk` lines until close.
/// Decode each chunk independently as standard padded base64. A complete reply has `bytes` decoded bytes.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum HistoryImageLine {
    Image { media_type: String, bytes: u64 },
    Chunk(String),
}

/// Parameters of `history.file`: a stored message and the path in its `[file]` line.
/// `~/` may be spelled out as the daemon's host home.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HistoryFileParams {
    pub id: MessageId,
    pub path: String,
}

/// `history.file` replies once with `file`, then with successive `chunk` lines until close.
/// Decode each chunk independently as standard padded base64. A complete reply has `bytes` decoded bytes.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum HistoryFileLine {
    File { name: String, bytes: u64 },
    Chunk(String),
}

/// Parameters of `list`. `all` adds stopped seats.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct ListParams {
    #[serde(default)]
    pub all: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ListResult {
    pub ids: Vec<String>,
    /// Left off the wire when empty, so a `list` with no entries reads as it always has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ListEntry>,
}

/// The name of the link the owner is switching off or on.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PeerSwitchParams {
    pub name: ValidId,
}

/// The switch as it is now, even if the durability or all waiter notices could not be confirmed.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PeerSwitchResult {
    pub off: bool,
    pub durable: bool,
    pub waits_ended: bool,
}

/// The fixed `peer.list` reason for a sealed off reply from the other install.
pub const PEER_OFF_THERE: &str = "it has switched this link off";

/// The fixed `peer.list` reason when the other install could not accept the caller's tailnet login.
pub const PEER_LOGIN_THERE: &str = "check tailnet login and peer log";

/// The result of `peer.list`: this daemon's own door, and what each paired daemon the caller may see said.
/// With no `[federation]` in the daemon's settings, both are empty.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerListResult {
    /// Why federation is off, when the settings ask for it and were refused. Told to the owner only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<String>,
    /// This daemon's own door, when federation is on. Told to the owner only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<PeerDoor>,
    #[serde(default)]
    pub peers: Vec<PeerEntry>,
}

/// The door paired daemons call this one through.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PeerDoor {
    /// The address it listens on, or should.
    pub address: String,
    pub listening: bool,
    /// Why it is not listening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PeerEntry {
    pub name: String,
    #[serde(flatten)]
    pub state: PeerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<PeerQueue>,
}

/// Owner-only details of the unsettled outbound queue for a peer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PeerQueue {
    pub waiting: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<PeerHold>,
}

/// Why the delivery worker is not advancing the queue. Listing a peer uses a separate exchange.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerHold {
    Unreachable {
        since: u64,
    },
    Starting {
        recipient: String,
    },
    /// The peer answered, but cannot complete the delivery yet.
    AtPeer,
    Unsupported,
    LocalFailure,
    #[serde(other)]
    Unknown,
}

/// The current view of a paired daemon. `since` is when it was first found so, in milliseconds since the
/// Unix epoch.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PeerState {
    /// There is no kept answer yet.
    Asking,
    /// Its running agents that this install may reach.
    Answered { agents: Vec<PeerAgent> },
    /// No connection could be made.
    Unreachable { since: u64 },
    /// It was reached and did not give a list. With no reason, check the key, names and addresses.
    Refused {
        since: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// It is in the settings and is not asked, and to the door it is nobody: its key file cannot be used.
    Off { reason: String },
    #[serde(other)]
    Unknown,
}

/// A running agent of a paired daemon.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PeerAgent {
    pub id: String,
    pub summary: String,
}

/// Parameters of `seat.new`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeatNewParams {
    pub name: SeatName,
    #[serde(default)]
    pub summary: String,
    /// Omitted means the agent caller, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<AgentId>,
    #[serde(
        default,
        deserialize_with = "deserialize_voice",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<ValidId>,
    #[serde(default)]
    pub responsibilities: String,
    /// Client-read text, not a path. Empty means no soul.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub skills: Vec<ValidId>,
    #[serde(default)]
    pub mcps: Vec<ValidId>,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub sandbox: SandboxConfig,
}

/// Parameters of `seat.update`: a patch. A field left out is kept; nullable fields can be cleared.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeatUpdateParams {
    pub name: SeatName,
    #[serde(default)]
    pub summary: Option<String>,
    /// Omitted keeps the lead; `null` clears it.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub lead: Option<Option<AgentId>>,
    /// Omitted keeps the section name; `null` or empty text clears it.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub section: Option<Option<String>>,
    /// Omitted keeps the voice; `null` clears it.
    #[serde(
        default,
        deserialize_with = "present_voice",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<Option<ValidId>>,
    #[serde(default)]
    pub responsibilities: Option<String>,
    /// Client-read text. Omitted keeps the soul; an empty string clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub harness: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub dir: Option<Option<PathBuf>>,
    #[serde(default)]
    pub skills: Option<Vec<ValidId>>,
    #[serde(default)]
    pub mcps: Option<Vec<ValidId>>,
    #[serde(default)]
    pub manage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxConfig>,
    /// Paths to remove from both grant lists, before applying additions. Each must be listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop: Vec<PathBuf>,
    /// Read-only folder grants to append.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ro_add: Vec<PathBuf>,
    /// Writable folder grants to append.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rw_add: Vec<PathBuf>,
    /// A login-only patch; null clears, absent leaves unchanged.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub logins: Option<Option<Vec<PathBuf>>>,
}

/// A field that is present, even as `null`, is `Some`: serde alone reads `null` as `None`, which here means "keep".
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn present_voice<'de, D>(deserializer: D) -> Result<Option<Option<ValidId>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_voice(deserializer).map(Some)
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeatShowParams {
    pub name: SeatName,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeatRmParams {
    pub name: SeatName,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeatRmResult {
    pub name: SeatName,
    pub removed: bool,
}

/// Parameters of `seat.choices`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SeatChoicesParams {
    pub name: SeatName,
}

/// What kind of option a [`SeatChoice`] offers.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceKind {
    Skill,
    Mcp,
    Model,
    Effort,
}

/// Where a [`SeatChoice`] comes from.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceSource {
    /// The seat's own folder (`seats/<name>/skills/` or `seats/<name>/mcps/`), or the seat's
    /// configured model or effort when not offered by the harness list.
    Seat,
    /// Every-seat default (`skills/defaults.toml`).
    Default,
    /// The atm state folder's shared `skills/` or `mcps/`.
    Library,
    /// What the seat's harness itself offers or has installed.
    Harness,
    /// Named in the seat file, but absent from every skill/MCP folder (`seat`, `default`, `library`).
    Missing,
}

/// One row returned by `seat.choices`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SeatChoice {
    pub kind: ChoiceKind,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub source: ChoiceSource,
    #[serde(default)]
    pub current: bool,
}

/// Reply to `seat.choices`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct SeatChoicesResult {
    /// The seat's harness that these choices were built for (`None` on older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default)]
    pub rows: Vec<SeatChoice>,
    /// Choice kinds a running agent for this seat applies at once via its in-session command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live: Vec<ChoiceKind>,
}

/// Reply to `me` (caller stamped by `who::caller`, never supplied by caller).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
// One reply per `me`: a boxed `SeatView` would save nothing worth the change of shape.
#[allow(clippy::large_enum_variant)]
pub enum MeResult {
    Person {
        address: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unboxed: bool,
    },
    Agent {
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unboxed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
    },
    Seat {
        view: SeatView,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        soul_path: Option<PathBuf>,
        notes_dir: PathBuf,
        handover_path: PathBuf,
        local_skills_dir: PathBuf,
        /// Its live schedules.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        schedules: Vec<ScheduleView>,
    },
    /// A boxed scheduled command, not the seat's agent run.
    Check { seat: SeatName },
    /// A restricted channel, not a person: its name and the people it may speak for.
    Channel {
        name: ValidId,
        people: Vec<ValidId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<ValidId>,
    },
}

/// The latest context measurement reported by the harness.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: u64,
    pub window: u64,
    /// `None` when the harness reported a zero window.
    pub percent: Option<u8>,
}

/// Parameters of `status`. Every reply line is a full snapshot; with `follow`, a new one whenever anything in it
/// changes, so a client that reconnects has only to read again.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct StatusParams {
    #[serde(default)]
    pub follow: bool,
}

/// One reply line of `status`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusLine {
    pub agents: Vec<AgentStatus>,
    /// Owner terminal only: the last completed update's result line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update: Option<String>,
    /// Owner terminal only: the identity of the result above, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_run: Option<String>,
    /// Owner only: unread messages and open blockers, keyed by full remote sender address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_owed: BTreeMap<String, PeerOwed>,
    /// Owner only: outbound queues whose head is held, keyed by peer install name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_holds: BTreeMap<String, PeerHold>,
    /// The machine starts agents unboxed, or an unboxed run is still alive after reconfiguration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unboxed: bool,
    /// Custom section headings by seat ID, including seats that are not running.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub section_names: BTreeMap<String, String>,
}

/// What a remote sender is owed, separate from the local agent rows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct PeerOwed {
    pub unseen: u64,
    /// Open blockers from this remote agent, by local message id, oldest first.
    pub blocked: Vec<String>,
}

/// What the daemon knows about one running agent, as the caller may see it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub id: String,
    pub harness: String,
    /// The model the agent was started with.
    pub model: Option<String>,
    /// The folder the agent was started in. Given to a person and to a `manage` agent; `None` for other callers.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Its seat's summary; empty for none.
    #[serde(default)]
    pub summary: String,
    pub work: Work,
    /// How full its context is, in percent, where the harness reports it.
    pub context: Option<u8>,
    /// How many tokens its context uses, where the harness reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Its context window in tokens, where the harness reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The harness can end a turn and stay up.
    pub interrupt: bool,
    /// After a person's interrupt: everything waiting for the agent is held until `by` writes or `until` passes.
    pub hold: Option<Hold>,
    /// The caller's open blockers from this agent (message ids), oldest first.
    #[serde(default)]
    pub blocked: Vec<String>,
    /// Messages from this agent to the caller the caller has not been shown.
    #[serde(default)]
    pub unseen: u64,
    /// The caller's messages to this agent that it has not yet taken in (waiting, held by an interrupt, or handed
    /// to the harness and not yet taken), oldest first: "not yet seen" beside each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untaken: Vec<String>,
    /// Who its seat reports to, or the agent that started it if it has no seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<String>,
    /// Whether its seat is configured to manage.
    #[serde(default, skip_serializing_if = "is_false")]
    pub manage: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Work {
    Idle,
    Working {
        /// When the turn began, in milliseconds since the Unix epoch.
        since: u64,
        /// The latest step's label.
        step: Option<String>,
        /// The message that started the turn, and its sender.
        message: Option<String>,
        from: Option<Address>,
        /// The schedule whose firing started the turn: it has no sender, its setter did not send it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub by: Address,
    /// Milliseconds since the Unix epoch.
    pub until: u64,
    /// How many messages the harness would not drop at the interrupt: they run before `by`'s next one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Parameters of `trace`: the latest `turns` turns of the agent's run (all before `before` when it is set), then,
/// with `follow`, what happens next.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TraceParams {
    pub id: String,
    #[serde(default)]
    pub follow: bool,
    #[serde(default = "one")]
    pub turns: usize,
    #[serde(default)]
    pub before: Option<u64>,
    /// The run the caller is reading, as a trace's `run` line named it: refused once that run has ended. None: the
    /// current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

fn one() -> usize {
    1
}

/// One reply line of `trace`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TraceLine {
    /// The run this trace is of, an opaque name: the first line of every trace reply. A later run of the agent has
    /// another, and numbers its turns and steps anew.
    Run(String),
    /// A turn begins.
    Turn(TurnStart),
    /// Right after its first line: `left_out` lines of turn `turn` are not sent, because a reply sends at most so
    /// much. A read of that turn alone (`before` the next) has the most room.
    Cut {
        turn: u64,
        left_out: u64,
    },
    Step(Step),
    Ended(TurnEnd),
    /// The backlog is sent; what follows is live. Only when following.
    Live(bool),
    /// Nothing more: not following, or the agent stopped.
    End(bool),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TurnStart {
    pub turn: u64,
    /// Milliseconds since the Unix epoch.
    pub at: u64,
    /// The message that started it, and its sender.
    pub message: Option<String>,
    pub from: Option<Address>,
    /// The schedule whose firing started it, which has no sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub turn: u64,
    pub at: u64,
    pub how: Ended,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ended {
    Answered,
    Interrupted { by: Address },
    Error { why: String },
    Stopped,
}

/// Parameters of `trace.step`: one tool result's body.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct StepBodyParams {
    pub id: String,
    pub step: u64,
    /// As in [`TraceParams::run`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StepBody {
    pub step: u64,
    pub body: String,
    /// The body was cut to the daemon's limit.
    pub truncated: bool,
}

/// Parameters of `interrupt`: end the agent's current turn; the agent stays up with its context.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InterruptParams {
    pub id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    pub id: String,
    pub turn: u64,
    /// When the hold for the interrupter ends; `None`: nothing is held.
    pub held_until: Option<u64>,
    /// How many messages the harness would not drop: the hold does not cover them, and they run first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: usize,
}

/// Parameters of `seen`: the caller has been shown its conversation `with` up to message `up_to`. Moves forward
/// only.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SeenParams {
    pub with: String,
    pub up_to: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SeenResult {
    pub unseen: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_shapes() {
        let line = StatusLine {
            agents: vec![
                AgentStatus {
                    id: "reviewer".into(),
                    harness: "claude".into(),
                    model: Some("opus".into()),
                    dir: Some("/home/ada/src/shop".into()),
                    summary: "Reviews PRs".into(),
                    work: Work::Working {
                        since: 5,
                        step: Some("Edit a.sql".into()),
                        message: Some("m17".into()),
                        from: Some("@ada".parse().unwrap()),
                        schedule: None,
                    },
                    context: Some(38),
                    context_tokens: Some(76_000),
                    context_window: Some(200_000),
                    interrupt: true,
                    hold: Some(Hold {
                        by: "@ada".parse().unwrap(),
                        until: 9,
                        kept: 0,
                    }),
                    blocked: vec!["m31".into()],
                    unseen: 2,
                    untaken: Vec::new(),
                    lead: Some("chief".into()),
                    manage: true,
                },
                AgentStatus {
                    id: "chief".into(),
                    harness: "pi".into(),
                    model: None,
                    dir: None,
                    summary: String::new(),
                    work: Work::Idle,
                    context: None,
                    context_tokens: None,
                    context_window: None,
                    interrupt: false,
                    hold: None,
                    blocked: vec![],
                    unseen: 0,
                    untaken: Vec::new(),
                    lead: None,
                    manage: false,
                },
            ],
            ..StatusLine::default()
        };
        let value = serde_json::to_value(&line).unwrap();
        assert_eq!(value["agents"][0]["dir"], json!("/home/ada/src/shop"));
        assert_eq!(value["agents"][1]["dir"], json!(null));
        assert_eq!(
            value["agents"][0]["work"],
            json!({"state": "working", "since": 5, "step": "Edit a.sql", "message": "m17", "from": "@ada"})
        );
        assert_eq!(
            value["agents"][0]["hold"],
            json!({"by": "@ada", "until": 9})
        );
        assert_eq!(value["agents"][0]["context_tokens"], 76_000);
        assert_eq!(value["agents"][0]["context_window"], 200_000);
        assert!(value["agents"][1].get("context_tokens").is_none());
        assert!(value["agents"][1].get("context_window").is_none());
        assert_eq!(value["agents"][1]["work"], json!({"state": "idle"}));
        assert_eq!(value["agents"][0]["lead"], "chief");
        assert!(value["agents"][1].get("lead").is_none());
        assert_eq!(value["agents"][0]["manage"], true);
        assert!(value["agents"][1].get("manage").is_none());
        // Round-tripping the second agent also checks that an omitted flag defaults to false.
        assert_eq!(serde_json::from_value::<StatusLine>(value).unwrap(), line);

        let p: StatusParams = serde_json::from_str("{}").unwrap();
        assert!(!p.follow);
    }

    #[test]
    fn status_section_names_are_optional_on_the_wire() {
        let old = json!({"agents": []});
        let mut status: StatusLine = serde_json::from_value(old.clone()).unwrap();
        assert!(status.section_names.is_empty());
        assert_eq!(serde_json::to_value(&status).unwrap(), old);

        status
            .section_names
            .insert("reviewer".into(), "Code review".into());
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(
            value,
            json!({"agents": [], "section_names": {"reviewer": "Code review"}})
        );
        assert_eq!(serde_json::from_value::<StatusLine>(value).unwrap(), status);
    }

    #[test]
    fn trace_shapes() {
        let p: TraceParams = serde_json::from_str(r#"{"id":"r"}"#).unwrap();
        assert_eq!(
            (p.id.as_str(), p.follow, p.turns, p.before, p.run),
            ("r", false, 1, None, None)
        );

        let cases = [
            (
                TraceLine::Turn(TurnStart {
                    turn: 4,
                    at: 1,
                    message: Some("m17".into()),
                    from: Some("@ada".parse().unwrap()),
                    schedule: None,
                }),
                json!({"turn": {"turn": 4, "at": 1, "message": "m17", "from": "@ada"}}),
            ),
            (
                TraceLine::Step(Step {
                    n: 3,
                    turn: 4,
                    kind: atm_core::step::StepKind::Text { text: "x".into() },
                }),
                json!({"step": {"n": 3, "turn": 4, "kind": "text", "text": "x"}}),
            ),
            (
                TraceLine::Ended(TurnEnd {
                    turn: 4,
                    at: 2,
                    how: Ended::Interrupted {
                        by: "@ada".parse().unwrap(),
                    },
                    usage: None,
                }),
                json!({"ended": {"turn": 4, "at": 2, "how": {"kind": "interrupted", "by": "@ada"}}}),
            ),
            (TraceLine::Live(true), json!({"live": true})),
            (TraceLine::Run("12.34".into()), json!({"run": "12.34"})),
            (
                TraceLine::Cut {
                    turn: 4,
                    left_out: 120,
                },
                json!({"cut": {"turn": 4, "left_out": 120}}),
            ),
            (TraceLine::End(true), json!({"end": true})),
        ];
        for (line, wire) in cases {
            assert_eq!(serde_json::to_value(&line).unwrap(), wire);
            assert_eq!(serde_json::from_value::<TraceLine>(wire).unwrap(), line);
        }
        assert_eq!(
            serde_json::to_value(Ended::Error { why: "w".into() }).unwrap(),
            json!({"kind": "error", "why": "w"})
        );
    }

    #[test]
    fn interrupt_and_seen_shapes() {
        let r = Interrupted {
            id: "r".into(),
            turn: 4,
            held_until: None,
            kept: 0,
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"id": "r", "turn": 4, "held_until": null})
        );
        let r = Interrupted { kept: 2, ..r };
        assert_eq!(serde_json::to_value(&r).unwrap()["kept"], 2);
        let p: SeenParams = serde_json::from_str(r#"{"with":"r","up_to":"m42"}"#).unwrap();
        assert_eq!((p.with.as_str(), p.up_to.as_str()), ("r", "m42"));
        let p: StepBodyParams = serde_json::from_str(r#"{"id":"r","step":7}"#).unwrap();
        assert_eq!(p.step, 7);
    }

    #[test]
    fn shapes() {
        let ok = Response {
            id: "1".into(),
            body: Body::Result(json!({"id": "r", "pid": 7})),
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert_eq!(text, r#"{"id":"1","result":{"id":"r","pid":7}}"#);
        let back: Response = serde_json::from_str(&text).unwrap();
        assert!(matches!(back.body, Body::Result(v) if v == json!({"id": "r", "pid": 7})));

        let err = Response {
            id: "1".into(),
            body: Body::Error(WireError::new(code::CONFLICT, "m")),
        };
        let text = serde_json::to_string(&err).unwrap();
        assert_eq!(
            text,
            r#"{"id":"1","error":{"code":"conflict","message":"m"}}"#
        );
        let back: Response = serde_json::from_str(&text).unwrap();
        assert!(matches!(back.body, Body::Error(e) if e.code == "conflict" && e.message == "m"));

        let p: StartParams = serde_json::from_str(r#"{"dir":"/x"}"#).unwrap();
        assert_eq!(p.dir, std::path::Path::new("/x"));
        assert!(p.id.is_none() && p.harness.is_none() && p.model.is_none());
        assert!(p.wrapper.is_empty() && p.args.is_empty());
        assert!(!p.manage);
        assert_eq!(p.sandbox, SandboxConfig::default());

        let p: SendParams = serde_json::from_str(r#"{"to":"a","body":"x"}"#).unwrap();
        assert_eq!((p.to.as_deref(), p.body.as_str()), (Some("a"), "x"));
        assert!(p.reply_to.is_none() && !p.blocker && !p.wait);
        let p: SendParams = serde_json::from_str(r#"{"reply_to":"m3","body":"x"}"#).unwrap();
        assert_eq!((p.to, p.reply_to.as_deref()), (None, Some("m3")));

        assert_eq!(
            serde_json::to_value(HistoryLine::End(true)).unwrap(),
            json!({"end": true})
        );

        let m = Message {
            via_channel: None,
            origin: None,
            firing: None,
            id: "m3".parse().unwrap(),
            from: "@ada".parse().unwrap(),
            to: "reviewer".parse().unwrap(),
            body: "hi".into(),
            reply_to: None,
            also_answers: Vec::new(),
            blocker: true,
            fyi: false,
            notice: false,
            final_text: false,
            edits: None,
            withdrawn: false,
            images: Vec::new(),
            files: Vec::new(),
            at: 5,
            sent_at: None,
        };
        let line = serde_json::to_value(HistoryLine::Message(m.clone())).unwrap();
        assert_eq!(line["message"]["from"], "@ada");
        assert_eq!(line["message"]["to"], "reviewer");
        match serde_json::from_value(line).unwrap() {
            HistoryLine::Message(back) => assert_eq!(back, m),
            other => panic!("{other:?}"),
        }

        let p: HistoryParams = serde_json::from_str("{}").unwrap();
        assert!(p.with.is_empty() && p.last.is_none() && !p.follow);
        let p: QuietParams = serde_json::from_str("{}").unwrap();
        assert!(p.for_ms.is_none());
    }

    #[test]
    fn old_start_params_load_without_seat_fields() {
        let old = json!({"id": "r", "harness": "pi", "model": null, "dir": "/x", "manage": true});
        let p: StartParams = serde_json::from_value(old).unwrap();
        assert_eq!(p.effort, None);
        assert!(serde_json::to_value(&p).unwrap().get("effort").is_none());
        assert!(p.seat.is_none() && !p.dir_explicit && p.manage_explicit.is_none());
        assert!(p.manage);

        let back: StartParams = serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
        assert_eq!(back.id.as_deref(), Some("r"));
        assert_eq!(back.harness.as_deref(), Some("pi"));
        assert!(back.seat.is_none() && !back.dir_explicit && back.manage_explicit.is_none());

        let seated: StartParams = serde_json::from_value(json!({
            "dir": "/x", "seat": "reviewer", "dir_explicit": true, "manage_explicit": false
        }))
        .unwrap();
        assert_eq!(seated.seat.as_deref(), Some("reviewer"));
        assert!(seated.dir_explicit);
        assert_eq!(seated.manage_explicit, Some(false));
    }

    #[test]
    fn older_status_keeps_percent_without_token_counts() {
        let status: AgentStatus = serde_json::from_value(json!({
            "id": "a", "harness": "claude", "work": {"state": "idle"},
            "context": 38, "interrupt": true
        }))
        .unwrap();
        assert_eq!(status.context, Some(38));
        assert_eq!((status.context_tokens, status.context_window), (None, None));
    }

    #[test]
    fn list_shapes() {
        let p: ListParams = serde_json::from_str("{}").unwrap();
        assert!(!p.all);
        let p: ListParams = serde_json::from_str(r#"{"all":true}"#).unwrap();
        assert!(p.all);

        let old: ListResult = serde_json::from_str(r#"{"ids":["a","b"]}"#).unwrap();
        assert_eq!(old.ids, ["a", "b"]);
        assert!(old.entries.is_empty());
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"ids": ["a", "b"]})
        );

        let r = ListResult {
            ids: vec!["a".into()],
            entries: vec![ListEntry {
                id: "a".into(),
                running: true,
                seat: true,
                summary: "Reviews".into(),
            }],
        };
        let back: ListResult = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back.ids, r.ids);
        assert_eq!(back.entries, r.entries);
    }

    #[test]
    fn peer_list_shapes() {
        // No federation: nothing on the wire but an empty list, and a reply without it reads the same.
        let off = PeerListResult::default();
        assert_eq!(serde_json::to_value(&off).unwrap(), json!({"peers": []}));
        assert_eq!(serde_json::from_str::<PeerListResult>("{}").unwrap(), off);

        let refused = PeerListResult {
            off: Some("two peers share one key".into()),
            ..PeerListResult::default()
        };
        assert_eq!(
            serde_json::to_value(&refused).unwrap(),
            json!({"off": "two peers share one key", "peers": []})
        );

        let result = PeerListResult {
            off: None,
            door: Some(PeerDoor {
                address: "127.0.0.1:7411".into(),
                listening: false,
                reason: Some("Address already in use (os error 98)".into()),
            }),
            peers: vec![
                PeerEntry {
                    queue: None,
                    name: "south".into(),
                    state: PeerState::Answered {
                        agents: vec![PeerAgent {
                            id: "builder".into(),
                            summary: "Builds".into(),
                        }],
                    },
                },
                PeerEntry {
                    queue: None,
                    name: "east".into(),
                    state: PeerState::Unreachable { since: 7 },
                },
                PeerEntry {
                    queue: None,
                    name: "west".into(),
                    state: PeerState::Refused {
                        since: 9,
                        reason: None,
                    },
                },
                PeerEntry {
                    queue: None,
                    name: "far".into(),
                    state: PeerState::Off {
                        reason: "its key file is missing".into(),
                    },
                },
            ],
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({
                "door": {
                    "address": "127.0.0.1:7411",
                    "listening": false,
                    "reason": "Address already in use (os error 98)",
                },
                "peers": [
                    {"name": "south", "state": "answered",
                     "agents": [{"id": "builder", "summary": "Builds"}]},
                    {"name": "east", "state": "unreachable", "since": 7},
                    {"name": "west", "state": "refused", "since": 9},
                    {"name": "far", "state": "off", "reason": "its key file is missing"},
                ],
            })
        );
        assert_eq!(
            serde_json::from_value::<PeerListResult>(value).unwrap(),
            result
        );
    }

    fn round_trip(me: &MeResult) -> serde_json::Value {
        let value = serde_json::to_value(me).unwrap();
        assert_eq!(
            &serde_json::from_value::<MeResult>(value.clone()).unwrap(),
            me
        );
        value
    }

    #[test]
    fn me_result_shapes() {
        let person = MeResult::Person {
            address: "@ada".into(),
            unboxed: false,
        };
        assert_eq!(
            round_trip(&person),
            json!({"kind": "person", "address": "@ada"})
        );

        let agent = MeResult::Agent {
            id: "x".into(),
            unboxed: false,
            context: None,
        };
        assert_eq!(round_trip(&agent), json!({"kind": "agent", "id": "x"}));

        let seat = MeResult::Seat {
            context: None,
            schedules: Vec::new(),
            view: SeatView {
                name: "reviewer".into(),
                running: true,
                unboxed: false,
                summary: "Reviews".into(),
                lead: Some("chief".parse().unwrap()),
                section: None,
                voice: None,
                responsibilities: "Review every PR.".into(),
                soul_bytes: Some(15),
                harness: Some("claude".into()),
                model: None,
                effort: None,
                dir: Some("/w".into()),
                manage: false,
                sandbox: SandboxConfig::default(),
                skills: vec![],
                mcps: vec![],
            },
            soul_path: Some("/r/seats/reviewer/soul.md".into()),
            notes_dir: "/r/seats/reviewer/notes".into(),
            handover_path: "/r/seats/reviewer/notes/handover.md".into(),
            local_skills_dir: "/r/seats/reviewer/skills".into(),
        };
        let value = round_trip(&seat);
        assert_eq!(value["kind"], "seat");
        assert_eq!(value["view"]["name"], "reviewer");
        assert_eq!(value["view"]["lead"], "chief");
        assert_eq!(value["view"]["soul_bytes"], 15);
        assert_eq!(value["soul_path"], "/r/seats/reviewer/soul.md");
        assert_eq!(
            value["handover_path"],
            "/r/seats/reviewer/notes/handover.md"
        );
    }

    #[test]
    fn seat_params_shapes() {
        let p: SeatNewParams = serde_json::from_str(r#"{"name":"reviewer"}"#).unwrap();
        assert_eq!(p.name, "reviewer");
        assert!(p.summary.is_empty() && p.responsibilities.is_empty());
        assert!(p.harness.is_none() && p.model.is_none() && p.dir.is_none());
        assert!(p.skills.is_empty() && p.mcps.is_empty() && !p.manage);
        assert_eq!(p.sandbox, SandboxConfig::default());
        assert!(p.lead.is_none());
        assert!(serde_json::to_value(&p).unwrap().get("lead").is_none());
        assert!(serde_json::from_str::<SeatNewParams>(r#"{"name":"a","lead":"@ada"}"#).is_err());

        let p: SeatShowParams = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(p.name, "a");
        let p: SeatRmParams = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        assert_eq!(p.name, "a");
        let r: SeatRmResult = serde_json::from_str(r#"{"name":"a","removed":true}"#).unwrap();
        assert!(r.removed);
    }

    #[test]
    fn seat_lead_patch_round_trips_omitted_clear_and_set() {
        for (value, expected) in [
            (json!({"name": "a"}), None),
            (json!({"name": "a", "lead": null}), Some(None)),
            (json!({"name": "a", "lead": "chief"}), Some(Some("chief"))),
        ] {
            let patch: SeatUpdateParams = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(patch.lead.as_ref().map(|lead| lead.as_deref()), expected);
            assert_eq!(
                serde_json::to_value(patch).unwrap().get("lead"),
                value.get("lead")
            );
        }
        assert!(
            serde_json::from_value::<SeatUpdateParams>(json!({"name":"a","lead":"../b"})).is_err()
        );
    }

    #[test]
    fn seat_voice_patch_round_trips_omitted_clear_and_set() {
        for (value, expected) in [
            (json!({"name": "a"}), None),
            (json!({"name": "a", "voice": null}), Some(None)),
            (
                json!({"name": "a", "voice": "voice-2"}),
                Some(Some("voice-2")),
            ),
        ] {
            let patch: SeatUpdateParams = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(patch.voice.as_ref().map(|voice| voice.as_deref()), expected);
            assert_eq!(
                serde_json::to_value(patch).unwrap().get("voice"),
                value.get("voice")
            );
        }
        let bad = json!({"name": "a", "voice": "Bad_Name"});
        assert!(serde_json::from_value::<SeatNewParams>(bad.clone()).is_err());
        assert!(serde_json::from_value::<SeatUpdateParams>(bad).is_err());
    }

    #[test]
    fn seat_update_is_a_patch() {
        // Left out: keep.
        let p: SeatUpdateParams = serde_json::from_str(r#"{"name":"a","summary":"s"}"#).unwrap();
        assert_eq!(p.summary.as_deref(), Some("s"));
        assert!(p.responsibilities.is_none());
        assert!(p.harness.is_none() && p.model.is_none() && p.dir.is_none());
        assert!(p.skills.is_none() && p.mcps.is_none());
        assert!(p.manage.is_none() && p.sandbox.is_none());

        // null: clear; a value: set.
        let p: SeatUpdateParams = serde_json::from_value(json!({
            "name": "a", "harness": null, "model": "m", "dir": null, "skills": [], "manage": false
        }))
        .unwrap();
        assert_eq!(p.harness, Some(None));
        assert_eq!(p.model, Some(Some("m".into())));
        assert_eq!(p.dir, Some(None));
        assert_eq!(p.skills, Some(vec![]));
        assert_eq!(p.manage, Some(false));

        // Each of keep, clear and set survives a round trip.
        let value = serde_json::to_value(&p).unwrap();
        let back: SeatUpdateParams = serde_json::from_value(value).unwrap();
        assert_eq!(back.harness, Some(None));
        assert_eq!(back.model, Some(Some("m".into())));
        assert_eq!(back.dir, Some(None));
        assert!(back.summary.is_none() && back.mcps.is_none() && back.sandbox.is_none());

        let keep: SeatUpdateParams = serde_json::from_str(r#"{"name":"a"}"#).unwrap();
        let value = serde_json::to_value(&keep).unwrap();
        assert!(value.get("harness").is_none(), "{value}");
        let back: SeatUpdateParams = serde_json::from_value(value).unwrap();
        assert!(back.harness.is_none() && back.model.is_none() && back.dir.is_none());
    }

    #[test]
    fn seat_choices_round_trip() {
        let params: SeatChoicesParams = serde_json::from_str(r#"{"name":"reviewer"}"#).unwrap();
        assert_eq!(params.name, "reviewer");
        assert_eq!(
            serde_json::to_value(&params).unwrap(),
            json!({"name": "reviewer"})
        );
        assert!(serde_json::from_str::<SeatChoicesParams>(r#"{"name":"@ada"}"#).is_err());

        let result = SeatChoicesResult {
            harness: Some("claude".into()),
            rows: vec![
                SeatChoice {
                    kind: ChoiceKind::Skill,
                    name: "local-notes".into(),
                    description: "Seat-only notes".into(),
                    source: ChoiceSource::Seat,
                    current: false,
                },
                SeatChoice {
                    kind: ChoiceKind::Skill,
                    name: "handover".into(),
                    description: "Keep handover up to date".into(),
                    source: ChoiceSource::Default,
                    current: false,
                },
                SeatChoice {
                    kind: ChoiceKind::Mcp,
                    name: "pull-requests".into(),
                    description: "https://issues.example.com/mcp".into(),
                    source: ChoiceSource::Library,
                    current: true,
                },
                SeatChoice {
                    kind: ChoiceKind::Model,
                    name: "claude-opus-5-5".into(),
                    description: "Opus".into(),
                    source: ChoiceSource::Harness,
                    current: true,
                },
                SeatChoice {
                    kind: ChoiceKind::Effort,
                    name: "high".into(),
                    description: String::new(),
                    source: ChoiceSource::Harness,
                    current: true,
                },
                SeatChoice {
                    kind: ChoiceKind::Skill,
                    name: "deleted-skill".into(),
                    description: String::new(),
                    source: ChoiceSource::Missing,
                    current: true,
                },
            ],
            live: vec![ChoiceKind::Model, ChoiceKind::Effort],
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({
                "harness": "claude",
                "rows": [
                    {
                        "kind": "skill",
                        "name": "local-notes",
                        "description": "Seat-only notes",
                        "source": "seat",
                        "current": false,
                    },
                    {
                        "kind": "skill",
                        "name": "handover",
                        "description": "Keep handover up to date",
                        "source": "default",
                        "current": false,
                    },
                    {
                        "kind": "mcp",
                        "name": "pull-requests",
                        "description": "https://issues.example.com/mcp",
                        "source": "library",
                        "current": true,
                    },
                    {
                        "kind": "model",
                        "name": "claude-opus-5-5",
                        "description": "Opus",
                        "source": "harness",
                        "current": true,
                    },
                    {
                        "kind": "effort",
                        "name": "high",
                        "description": "",
                        "source": "harness",
                        "current": true,
                    },
                    {
                        "kind": "skill",
                        "name": "deleted-skill",
                        "description": "",
                        "source": "missing",
                        "current": true,
                    },
                ],
                "live": ["model", "effort"],
            })
        );
        assert_eq!(
            serde_json::from_value::<SeatChoicesResult>(value).unwrap(),
            result
        );

        // Older replies without `harness` or `live` default to None/empty, and both are omitted when absent.
        let older = json!({
            "rows": [
                {
                    "kind": "model",
                    "name": "opus",
                    "description": "Latest Opus",
                    "source": "harness",
                    "current": true,
                }
            ]
        });
        let decoded: SeatChoicesResult = serde_json::from_value(older.clone()).unwrap();
        assert_eq!(decoded.harness, None);
        assert!(decoded.live.is_empty());
        assert_eq!(serde_json::to_value(&decoded).unwrap(), older);

        let empty: SeatChoicesResult = serde_json::from_str("{}").unwrap();
        assert!(empty.harness.is_none() && empty.rows.is_empty() && empty.live.is_empty());
        let minimal: SeatChoice = serde_json::from_value(json!({
            "kind": "effort",
            "name": "low",
            "source": "harness",
        }))
        .unwrap();
        assert_eq!(minimal.description, "");
        assert!(!minimal.current);
    }
}
