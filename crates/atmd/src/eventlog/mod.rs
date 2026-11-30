//! Ordered, single-writer JSONL streams.
//!
//! # Disk format
//! `<state>/log/events/NNNNNNNN.jsonl` and `<state>/log/raw/NNNNNNNN.jsonl`
//! contain UTF-8 JSON envelopes, one per newline-terminated record, for example:
//! `{"seq":1,"ts":"2023-11-14T22:13:20Z","kind":"started","body":{}}`.
//! Segment names are their first sequence number, padded to at least eight digits
//! and sorted numerically. Sequence numbers default to 1 independently per stream.
//! An empty newest segment reserves its filename's sequence for the next append.
//! The persistent `.lock` file is advisory-locked exclusively and never unlinked.
//! `<state>/log/format` contains exactly `1` followed by a newline. Open creates
//! and syncs it if absent, and rejects any other contents with `UnsupportedFormat`.
//! Initial publication uses a synced `.format-<pid>-<id>.tmp` hard-linked into
//! place without replacement; crash leftovers with that prefix can be discarded.
//!
//! Open lists segments and validates only the newest. Its unterminated final
//! record is truncated and reported with a tracing warning; malformed complete
//! lines are errors. Replay validates the older segments it reads, including
//! increasing sequence order across files; it never repairs files.
//!
//! Segments rotate before a record would exceed 16 MiB in a nonempty file; an
//! oversized record occupies its own segment and is never split. Events are
//! synced before acknowledgement and retained forever. Raw records are not
//! individually synced; their segment is synced when rotated or normally closed.
//! On open, raw segments with filesystem mtimes strictly older than 14 days are
//! pruned. Before deleting a nonempty newest segment, an empty successor named
//! by the next sequence is created and the directory synced. The empty newest
//! segment is never pruned: its name preserves the high-water mark even if every
//! old record is removed. Prune failures warn with the affected path rather than
//! prevent raw opening; failed successor preparation keeps all old segments.
//!
//! # Durability and watching
//! Subscribers receive successful appends in order, not historical records.
//! A bounded live channel can return `Lagged`; use replay to recover a gap.
//! To watch without leaving a gap: subscribe first, then `read_from(.., cursor)`,
//! then discard live envelopes with `seq <=` the last replayed sequence. Continue
//! advancing the cursor as live envelopes are delivered. Replaying before
//! subscribing leaves a gap. If the receiver lags during catch-up, replay again.
//!
//! Replay is not bounded by acknowledgements: it can return a record before its
//! append was acknowledged, including while an events sync is pending or after
//! it failed. `WriteOutcomeUnknown` and `TimeoutAfterHandover` both mean a record
//! may be in the log; lack of an acknowledgement is not evidence of absence.
//! Raw sequence numbers are unique per OS boot: after a power cut, unsynced raw
//! records can vanish and their numbers can be reused. The same applies to an
//! events record observed by replay before its sync completed. A cursor kept
//! across reboot can therefore skip new records; consumers must account for this.
//!
//! Open and replay perform blocking work with no internal timeout. Async callers
//! must run them on detached threads, never `spawn_blocking` (a hung filesystem
//! would otherwise prevent runtime shutdown). They remain safe to call on any
//! thread, including a Tokio worker, but can block that caller.
//!
//! # Daemon lifecycle
//! Resolve a relative state directory to an absolute path before daemonization
//! changes the working directory, but open the log only after `daemonize()`.
//! Log handles must not be used after fork: the child does not inherit the
//! writer thread. The writer explicitly unlocks on drop despite inherited
//! descriptors waiting for exec. Dropping the last handle is asynchronous,
//! so reopening before the writer ends can still briefly return `Locked`.
//! Append's deadline uses Tokio time. Tests using a paused clock must not use a
//! real log: clock auto-advance races the real writer's filesystem I/O.
//! Subscribers do not see `Closed` while any handle lives, even if the writer
//! stopped. A stopped writer is detected through append errors; the owner must
//! tear down its watchers when appropriate.

mod format;
mod lock;
mod reader;
mod state;
mod writer;

pub use reader::read_from;
pub use state::state_dir;
pub use writer::init_journal;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

/// A persisted event. Sequence numbers are scoped to one stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub seq: u64,
    pub ts: DateTime<Utc>,
    pub kind: String,
    pub body: serde_json::Value,
}

/// Independent streams with different durability and retention policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Events,
    Raw,
}

impl Stream {
    fn directory(self, state: &Path) -> PathBuf {
        state.join("log").join(match self {
            Self::Events => "events",
            Self::Raw => "raw",
        })
    }

    const fn sync_each_record(self) -> bool {
        matches!(self, Self::Events)
    }
}

/// Persistence errors distinguish known-unwritten appends from unknown outcomes.
/// `WriteOutcomeUnknown` and `TimeoutAfterHandover` both mean the record may be
/// in the log (including visible to replay). Do not blindly retry either one.
/// An `Io` error from append means this append wrote nothing.
#[derive(Debug, thiserror::Error)]
pub enum EventLogError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// A write was attempted, possibly partially, or its subsequent sync failed.
    #[error("{path}: append outcome unknown (may be in the log): {source}")]
    WriteOutcomeUnknown {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: line {line}: {reason}")]
    Corrupt {
        path: PathBuf,
        line: u64,
        reason: String,
    },
    #[error("unsupported log format in {path}: {contents:?} (expected bytes [49, 10])")]
    UnsupportedFormat { path: PathBuf, contents: Vec<u8> },
    #[error("stream already locked: {0}")]
    Locked(PathBuf),
    #[error("event log writer is closed")]
    Closed,
    #[error("append timed out before hand-over; nothing was written")]
    TimeoutBeforeHandover,
    #[error("append timed out after hand-over; outcome unknown")]
    TimeoutAfterHandover,
    #[error("event log sequence numbers exhausted")]
    SequenceExhausted,
}

fn io_error(path: &Path, source: std::io::Error) -> EventLogError {
    EventLogError::Io {
        path: path.to_owned(),
        source,
    }
}

fn corrupt(path: &Path, line: u64, reason: impl ToString) -> EventLogError {
    EventLogError::Corrupt {
        path: path.to_owned(),
        line,
        reason: reason.to_string(),
    }
}

/// Sequence policy of the organization journal, not of generic streams.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OrgSequence(u64);

impl OrgSequence {
    pub(crate) const MAX: u64 = (1 << 53) - 1;

    pub(crate) fn new(base: u64) -> Option<Self> {
        (1..=Self::MAX).contains(&base).then_some(Self(base))
    }

    pub(crate) fn contains(self, seq: u64) -> bool {
        (self.0..=Self::MAX).contains(&seq)
    }

    /// Normalize a scan position, not a committed high-water mark.
    pub(crate) fn scan_cursor(self, after: u64) -> u64 {
        after.max(self.0 - 1)
    }

    /// Zero means no committed record, even when the first number is high.
    pub(crate) fn expected_next(self, last: u64) -> Option<u64> {
        if last == 0 {
            Some(self.0)
        } else {
            last.checked_add(1).filter(|&seq| seq <= Self::MAX)
        }
    }
}

impl Default for OrgSequence {
    fn default() -> Self {
        Self(1)
    }
}

struct Append {
    ts: DateTime<Utc>,
    kind: String,
    body: serde_json::Value,
    reply: oneshot::Sender<Result<u64, EventLogError>>,
    // The worker, not the waiting caller, owns the in-flight slot.
    _permit: OwnedSemaphorePermit,
}

/// Cheaply cloned handle to one detached writer thread. Drop never joins it.
#[derive(Debug, Clone)]
pub struct EventLog {
    requests: mpsc::Sender<Append>,
    slot: Arc<Semaphore>,
    events: broadcast::Sender<Arc<Envelope>>,
}

impl EventLog {
    /// Opens a stream exclusively. Blocking, without an internal timeout.
    /// Async callers must use a detached thread, never `spawn_blocking`.
    pub fn open(state_dir: &Path, stream: Stream) -> Result<Self, EventLogError> {
        Self::open_stream(state_dir, stream, false).map(|(log, _, _)| log)
    }

    pub(crate) fn open_organization(
        state_dir: &Path,
    ) -> Result<(Self, OrgSequence, Option<u64>), EventLogError> {
        let (log, sequence, next) = Self::open_stream(state_dir, Stream::Events, true)?;
        Ok((log, sequence.ok_or(EventLogError::Closed)?, next))
    }

    fn open_stream(
        state_dir: &Path,
        stream: Stream,
        organization: bool,
    ) -> Result<(Self, Option<OrgSequence>, Option<u64>), EventLogError> {
        let directory = stream.directory(state_dir);
        let (requests, mut receiver) = mpsc::channel::<Append>(1);
        let (events, _) = broadcast::channel(1024);
        let publish = events.clone();
        let (started, ready) = std::sync::mpsc::sync_channel(1);
        let thread_path = directory.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::Builder::new()
            .name(format!("atmd-log-{stream:?}"))
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    let mut writer = match writer::Writer::open(&thread_path, stream, organization)
                    {
                        Ok(writer) => writer,
                        Err(error) => {
                            let _ = started.send(Err(error));
                            return;
                        }
                    };
                    if started.send(Ok(writer.opening())).is_err() {
                        return;
                    }
                    while let Some(request) = receiver.blocking_recv() {
                        let result = writer.append(request.ts, request.kind, request.body);
                        let failed = result.is_err()
                            && !(organization
                                && matches!(result, Err(EventLogError::SequenceExhausted)));
                        let result = result.map(|envelope| {
                            let seq = envelope.seq;
                            let _ = publish.send(Arc::new(envelope));
                            seq
                        });
                        let _ = request.reply.send(result);
                        if failed {
                            break;
                        }
                    }
                    if let Err(error) = writer.close() {
                        tracing::warn!(%error, "Cannot sync closed event log");
                    }
                })
            })
            .map_err(|e| io_error(&directory, e))?;
        // std receive is safe even if open was mistakenly called inside Tokio.
        let (sequence, next) = ready.recv().map_err(|_| EventLogError::Closed)??;
        Ok((
            Self {
                requests,
                slot: Arc::new(Semaphore::new(1)),
                events,
            },
            sequence,
            next,
        ))
    }

    /// Persists an envelope, bounded by five seconds including admission.
    /// `WriteOutcomeUnknown`, after-hand-over timeout, or cancellation can leave
    /// a record in the log; do not auto-retry. `Io` means this append wrote nothing.
    pub async fn append(
        &self,
        ts: DateTime<Utc>,
        kind: &str,
        body: serde_json::Value,
    ) -> Result<u64, EventLogError> {
        self.append_with_timeout(ts, kind, body, Duration::from_secs(5))
            .await
    }

    async fn append_with_timeout(
        &self,
        ts: DateTime<Utc>,
        kind: &str,
        body: serde_json::Value,
        timeout: Duration,
    ) -> Result<u64, EventLogError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let permit = tokio::time::timeout_at(deadline, Arc::clone(&self.slot).acquire_owned())
            .await
            .map_err(|_| EventLogError::TimeoutBeforeHandover)?
            .map_err(|_| EventLogError::Closed)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(EventLogError::TimeoutBeforeHandover);
        }
        let (reply, response) = oneshot::channel();
        self.requests
            .try_send(Append {
                ts,
                kind: kind.to_owned(),
                body,
                reply,
                _permit: permit,
            })
            .map_err(|_| EventLogError::Closed)?;
        tokio::time::timeout_at(deadline, response)
            .await
            .map_err(|_| EventLogError::TimeoutAfterHandover)?
            .map_err(|_| EventLogError::Closed)?
    }

    /// Subscribes to future commits. A slow receiver gets `RecvError::Lagged`.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Envelope>> {
        self.events.subscribe()
    }
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
