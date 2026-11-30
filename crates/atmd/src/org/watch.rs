//! EVENTS-only cursor reads. Cursor zero means all retained history; topics
//! match kind prefixes (an empty list means all). Timestamps on watch frames
//! are RFC3339 UTC with `Z`, preserving subsecond precision.

use std::{collections::VecDeque, sync::Arc};

use serde::Deserialize;
use tokio::sync::broadcast;

use super::{storage::Reader, OrgHandle, OrgServiceError};
use crate::eventlog::{Envelope, OrgSequence};

pub(super) const TAIL_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug)]
pub(super) struct ReadAccess {
    pub reader: Reader,
    pub notice_attempts: super::tasks::NoticeAttempts,
}

/// Count and byte bounded pages. Continue after the last returned sequence.
/// An empty result means no matches at the captured committed high-water mark,
/// not that no future events can match. Raw logs are not exposed here.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TailParams {
    pub after_seq: u64,
    pub limit: usize,
    pub topics: Vec<String>,
}

impl Default for TailParams {
    fn default() -> Self {
        Self {
            after_seq: 0,
            limit: 100,
            topics: Vec::new(),
        }
    }
}

impl OrgHandle {
    fn reads(&self) -> Result<&ReadAccess, OrgServiceError> {
        self.status()?;
        self.reads
            .as_ref()
            .ok_or_else(|| OrgServiceError::Unavailable("log reader not configured".into()))
    }

    pub(crate) fn journal_sequence(&self) -> Result<OrgSequence, OrgServiceError> {
        self.status()?;
        // In-memory actor fixtures have no reader and use the default origin.
        #[cfg(test)]
        if self.reads.is_none() {
            return Ok(OrgSequence::default());
        }
        Ok(self.reads()?.reader.sequence)
    }

    pub async fn tail(&self, params: TailParams) -> Result<Vec<Envelope>, OrgServiceError> {
        if !(1..=1000).contains(&params.limit) {
            return Err(OrgServiceError::InvalidParams(
                "limit must be between 1 and 1000".into(),
            ));
        }
        let reads = self.reads()?;
        let fence = self.status()?;
        let mut scanned = reads.reader.sequence.scan_cursor(params.after_seq);
        let mut result = Vec::new();
        let mut bytes = 2; // JSON array brackets; one extra comma per record is conservative.
        while scanned < fence {
            let page = reads.reader.page(scanned, fence, &params.topics).await?;
            self.status()?;
            scanned = page.scanned;
            for record in page.records {
                let size = serde_json::to_vec(&record)
                    .map_err(|e| OrgServiceError::Unavailable(e.to_string()))?
                    .len()
                    + 1;
                if bytes + size > TAIL_BYTES {
                    return if result.is_empty() {
                        Err(OrgServiceError::Oversized(record.seq))
                    } else {
                        Ok(result)
                    };
                }
                bytes += size;
                result.push(record);
                if result.len() == params.limit {
                    return Ok(result);
                }
            }
        }
        Ok(result)
    }

    /// Subscribe BEFORE capturing the replay fence. Replay and live records
    /// overlap deliberately; EventWatch discards all seq <= its scanned cursor.
    pub fn watch(&self, topics: Vec<String>, cursor: u64) -> Result<EventWatch, OrgServiceError> {
        let cursor = self.reads()?.reader.sequence.scan_cursor(cursor);
        let live = self.committed.subscribe();
        let fence = self.status()?;
        Ok(EventWatch {
            org: self.clone(),
            live,
            topics,
            cursor,
            fence,
            replay: VecDeque::new(),
            pending: None,
        })
    }
}

/// A watch holds at most one replay page and one pending live record. Dropping
/// it cancels future delivery, not the shared filesystem worker. `next` may be
/// cancelled safely: pending live data survives a cancelled gap replay.
pub struct EventWatch {
    org: OrgHandle,
    live: broadcast::Receiver<Arc<Envelope>>,
    topics: Vec<String>,
    cursor: u64,
    fence: u64,
    replay: VecDeque<Arc<Envelope>>,
    pending: Option<Arc<Envelope>>,
}

impl EventWatch {
    pub async fn next(&mut self) -> Result<Option<Arc<Envelope>>, OrgServiceError> {
        loop {
            self.org.status()?;
            if let Some(record) = self.replay.pop_front() {
                return Ok(Some(record));
            }
            if self.cursor < self.fence {
                let page = self
                    .org
                    .reads()?
                    .reader
                    .page(self.cursor, self.fence, &self.topics)
                    .await?;
                self.org.status()?;
                self.cursor = page.scanned;
                self.replay.extend(page.records.into_iter().map(Arc::new));
                continue;
            }
            if let Some(record) = &self.pending {
                if record.seq <= self.cursor {
                    self.pending = None;
                    continue;
                }
                if record.seq > self.cursor.saturating_add(1) {
                    // Never skip a committed hole, even without a Lagged signal.
                    // Keep this record pending while disk supplies its predecessors.
                    self.fence = record.seq.saturating_sub(1);
                    continue;
                }
                self.cursor = record.seq;
                if matches(&self.topics, &record.kind) {
                    return Ok(self.pending.take());
                }
                self.pending = None;
                continue;
            }
            tokio::select! {
                changed = self.org.health.changed() => {
                    changed.map_err(|_| self.org.closed_error())?;
                }
                record = self.live.recv() => match record {
                    Ok(record) => self.pending = Some(record),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Keep this subscription: the new replay may itself
                        // overlap live records or lag again during catch-up.
                        self.fence = self.org.status()?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                }
            }
        }
    }
}

pub(super) fn matches(topics: &[String], kind: &str) -> bool {
    topics.is_empty() || topics.iter().any(|prefix| kind.starts_with(prefix))
}

pub(crate) fn message(record: &Envelope) -> atm_protocol::DaemonMessage {
    atm_protocol::DaemonMessage::event(
        record
            .kind
            .split('.')
            .next()
            .unwrap_or(&record.kind)
            .to_owned(),
        record.seq,
        record
            .ts
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        record.kind.clone(),
        record.body.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_org::{ControlAudit, OrgCommand};
    use tokio_util::sync::CancellationToken;

    const BASE: u64 = 1_000_000_000;

    fn reserve(dir: &std::path::Path) -> std::path::PathBuf {
        let events = dir.join("log/events");
        std::fs::create_dir_all(&events).unwrap();
        let marker = events.join(format!("{BASE:08}.jsonl"));
        std::fs::write(&marker, []).unwrap();
        marker
    }

    fn command(n: u64) -> OrgCommand {
        OrgCommand::ControlSent(ControlAudit {
            pane: "%1".into(),
            action: serde_json::json!({"n": n}),
        })
    }

    fn project() -> OrgCommand {
        OrgCommand::RegisterProject {
            project_id: "demo".parse().unwrap(),
            root: "/demo".into(),
            move_root: false,
        }
    }

    async fn take(watch: &mut EventWatch) -> Result<u64, OrgServiceError> {
        let event = tokio::time::timeout(std::time::Duration::from_secs(60), watch.next())
            .await
            .unwrap()?;
        Ok(event.unwrap().seq)
    }

    #[tokio::test]
    async fn declared_origin_watch_installed_on_empty_journal() {
        let dir = tempfile::tempdir().unwrap();
        reserve(dir.path());
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
        let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut all = org.watch(vec![], 0).unwrap();
        let mut filtered = org.watch(vec!["control.".into()], 0).unwrap();
        assert_eq!(org.status().unwrap(), 0);
        assert!(org.tail(TailParams::default()).await.unwrap().is_empty());
        org.execute(project(), now).await.unwrap();
        org.execute(command(2), now).await.unwrap();
        assert_eq!(take(&mut all).await.unwrap(), BASE);
        assert_eq!(take(&mut all).await.unwrap(), BASE + 1);
        assert_eq!(take(&mut filtered).await.unwrap(), BASE + 1);
        for (cursor, expected) in [
            (0, vec![BASE, BASE + 1]),
            (BASE - 1, vec![BASE, BASE + 1]),
            (BASE, vec![BASE + 1]),
            (BASE + 4, vec![]),
        ] {
            let rows = org
                .tail(TailParams {
                    after_seq: cursor,
                    ..TailParams::default()
                })
                .await
                .unwrap();
            assert_eq!(
                rows.into_iter().map(|r| r.seq).collect::<Vec<_>>(),
                expected
            );
        }
        cancel.cancel();
    }

    #[tokio::test]
    async fn declared_origin_lag_deduplicates_replay_and_detects_filtered_hole() {
        for hole in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let marker = reserve(dir.path());
            let cancel = CancellationToken::new();
            let mut org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
            // Drive a small live stream with real, already-applied receipts.
            // The real writer remains authoritative for reads and replay.
            let (publish, _) = broadcast::channel(2);
            org.committed = publish.clone();
            let mut watch = org.watch(vec!["control.".into()], 0).unwrap();
            let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            for n in 0..4 {
                let entry = if n == 1 { project() } else { command(n) };
                let committed = org.execute(entry, now).await.unwrap().pop().unwrap();
                assert_eq!(committed.seq, BASE + n);
                publish.send(Arc::new(committed)).unwrap();
            }
            assert_eq!(org.status().unwrap(), BASE + 3);
            if hole {
                // Remove a committed nonmatching event after open to simulate
                // corrupt replay independently of startup validation.
                let rows = std::fs::read_to_string(&marker).unwrap();
                let mut rows = rows.lines().collect::<Vec<_>>();
                rows.remove(1);
                std::fs::write(&marker, rows.join("\n") + "\n").unwrap();
                let error = take(&mut watch).await.unwrap_err();
                assert!(
                    error.to_string().contains(&(BASE + 1).to_string()),
                    "{error}"
                );
            } else {
                assert_eq!(take(&mut watch).await.unwrap(), BASE);
                assert_eq!(take(&mut watch).await.unwrap(), BASE + 2);
                assert_eq!(take(&mut watch).await.unwrap(), BASE + 3);
                let next = org.execute(command(4), now).await.unwrap().pop().unwrap();
                publish.send(Arc::new(next)).unwrap();
                assert_eq!(take(&mut watch).await.unwrap(), BASE + 4);
            }
            cancel.cancel();
        }
    }

    #[tokio::test]
    async fn live_gap_replays_missing_records_before_advancing_cursor() {
        for filtered in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cancel = CancellationToken::new();
            let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
            let topics = if filtered {
                vec!["control".into()]
            } else {
                vec![]
            };
            let mut watch = org.watch(topics, 0).unwrap();
            let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            org.execute(
                OrgCommand::RegisterProject {
                    project_id: "demo".parse().unwrap(),
                    root: "/demo".into(),
                    move_root: false,
                },
                now,
            )
            .await
            .unwrap();
            org.execute(
                OrgCommand::ControlSent(ControlAudit {
                    pane: "%1".into(),
                    action: serde_json::json!({"n": 2}),
                }),
                now,
            )
            .await
            .unwrap();
            // Fault injection: omit notifications without a Lagged signal.
            // Committed records remain on disk, so the next live seq reveals the gap.
            watch.live = org.committed.subscribe();
            org.execute(
                OrgCommand::ControlSent(ControlAudit {
                    pane: "%1".into(),
                    action: serde_json::json!({"n": 3}),
                }),
                now,
            )
            .await
            .unwrap();
            for expected in if filtered { 2..=3 } else { 1..=3 } {
                let record = tokio::time::timeout(std::time::Duration::from_secs(60), watch.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(record.seq, expected);
            }
            cancel.cancel();
        }
    }
}
