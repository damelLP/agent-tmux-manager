//! Private outbound journal, independent of local inbox and directory availability.

use super::{mail::MatchedReceipt, SETUP};
use crate::{
    eventlog::{read_from, EventLog, EventLogError, Stream},
    peer_transport::MAX_IO,
};
use atm_core::HostId;
use atm_org::AgentId;
use atm_protocol::PeerFrame;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_PENDING: usize = 128;
const QUEUED: &str = "peer.queued";
const RECEIPT: &str = "peer.receipt";

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("peer outbox at capacity")]
    Full,
    #[error("peer note body must be nonblank and fit in one peer frame")]
    InvalidNote,
    #[error("peer outbox is busy or stopped")]
    Unavailable,
    #[error("invalid peer outbox fact at sequence {0}")]
    InvalidFact(u64),
    #[error("peer outbox open timed out")]
    OpenTimeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Log(#[from] EventLogError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    #[cfg(test)]
    pub(super) fn is_locked(&self) -> bool {
        matches!(self, Self::Log(EventLogError::Locked(_)))
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Note {
    pub(super) local: HostId,
    pub(super) host: HostId,
    pub(super) from: AgentId,
    pub(super) to: AgentId,
    pub(super) body: String,
}

impl Note {
    fn frame(&self, id: u64) -> PeerFrame {
        PeerFrame::Send {
            id,
            from: self.from.to_string(),
            to: self.to.to_string(),
            body: self.body.clone(),
        }
    }

    fn validate(&self) -> Result<(), Error> {
        // Include the delimiter, escapes and the largest possible journal ID.
        if self.local == self.host
            || self.body.trim().is_empty()
            || serde_json::to_vec(&self.frame(u64::MAX))?.len() >= MAX_IO
        {
            return Err(Error::InvalidNote);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    local: HostId,
    host: HostId,
    id: u64,
    accepted: bool,
}

pub(super) struct Journal {
    log: EventLog,
    pending: BTreeMap<u64, Note>,
}

impl Journal {
    pub(super) async fn open(root: PathBuf) -> Result<Self, Error> {
        let (send, receive) = oneshot::channel();
        std::thread::Builder::new()
            .name("atmd-peer-outbound-replay".into())
            .spawn(move || {
                let _ = send.send(Self::load(root));
            })?;
        tokio::time::timeout(SETUP, receive)
            .await
            .map_err(|_| Error::OpenTimeout)?
            .map_err(|_| Error::Unavailable)?
    }

    fn load(root: PathBuf) -> Result<Self, Error> {
        // Take the writer lock before replaying; no other writer can advance it.
        let log = EventLog::open(&root, Stream::Events)?;
        let mut journal = Self {
            log,
            pending: BTreeMap::new(),
        };
        for row in read_from(&root, Stream::Events, 0) {
            let row = row?;
            match row.kind.as_str() {
                QUEUED => {
                    let note: Note = serde_json::from_value(row.body)?;
                    note.validate()?;
                    if row.seq == 0 || journal.pending.len() >= MAX_PENDING {
                        return Err(Error::InvalidFact(row.seq));
                    }
                    journal.pending.insert(row.seq, note);
                }
                RECEIPT => {
                    let receipt: Receipt = serde_json::from_value(row.body)?;
                    if !journal.matches(&receipt.local, &receipt.host, receipt.id) {
                        return Err(Error::InvalidFact(row.seq));
                    }
                    journal.pending.remove(&receipt.id);
                }
                _ => return Err(Error::InvalidFact(row.seq)),
            }
        }
        Ok(journal)
    }

    pub(super) async fn queue(&mut self, note: Note) -> Result<u64, Error> {
        note.validate()?;
        if self.pending.len() >= MAX_PENDING {
            return Err(Error::Full);
        }
        let seq = self
            .log
            .append(chrono::Utc::now(), QUEUED, serde_json::to_value(&note)?)
            .await?;
        self.pending.insert(seq, note);
        Ok(seq)
    }

    fn matches(&self, local: &HostId, peer: &HostId, id: u64) -> bool {
        self.pending
            .get(&id)
            .is_some_and(|note| &note.local == local && &note.host == peer)
    }

    pub(super) fn next(&self, local: &HostId, peer: &HostId) -> Option<PeerFrame> {
        self.pending.iter().find_map(|(&id, note)| {
            (&note.local == local && &note.host == peer).then(|| note.frame(id))
        })
    }

    /// `peer` must come from the paired TLS stream, not a frame field. A
    /// matched negative receipt is terminal and remains distinct from success.
    pub(super) async fn resolve(
        &mut self,
        local: &HostId,
        peer: &HostId,
        frame: PeerFrame,
    ) -> Result<Option<bool>, Error> {
        let PeerFrame::Receipt { id, accepted } = frame else {
            return Ok(None);
        };
        if !self.matches(local, peer, id) {
            return Ok(None);
        }
        let receipt = Receipt {
            local: local.clone(),
            host: peer.clone(),
            id,
            accepted,
        };
        self.log
            .append(chrono::Utc::now(), RECEIPT, serde_json::to_value(receipt)?)
            .await?;
        self.pending.remove(&id);
        Ok(Some(accepted))
    }
}

enum Request {
    Queue(Note, oneshot::Sender<Result<u64, Error>>),
    Next(HostId, HostId, oneshot::Sender<Option<PeerFrame>>),
    Receipt(
        HostId,
        MatchedReceipt,
        oneshot::Sender<Result<Option<bool>, Error>>,
    ),
}

#[derive(Clone)]
pub(super) struct Outbox(mpsc::Sender<Request>);

impl Outbox {
    pub(super) async fn start(root: PathBuf, cancel: CancellationToken) -> Result<Self, Error> {
        let mut journal = Journal::open(root.join("peer-outbound")).await?;
        let (send, mut receive) = mpsc::channel::<Request>(1);
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    next = receive.recv() => next,
                };
                let Some(next) = next else { break };
                // An uncertain write must not leave a divergent projection.
                let stop = match next {
                    Request::Queue(note, reply) if !reply.is_closed() => {
                        let result = journal.queue(note).await;
                        let stop = matches!(result, Err(Error::Log(_)));
                        let _ = reply.send(result);
                        stop
                    }
                    Request::Queue(..) => false,
                    Request::Next(local, peer, reply) => {
                        let _ = reply.send(journal.next(&local, &peer));
                        false
                    }
                    Request::Receipt(local, receipt, reply) => {
                        // Once admitted the writer owns this, even if the TCP
                        // waiter is cancelled: Seats is not the commit point.
                        let result = receipt.resolve(&mut journal, &local).await;
                        let stop = matches!(result, Err(Error::Log(_)));
                        let _ = reply.send(result);
                        stop
                    }
                };
                if stop {
                    break;
                }
            }
        });
        Ok(Self(send))
    }

    pub(super) async fn queue(&self, note: Note) -> Result<u64, Error> {
        let (send, receive) = oneshot::channel();
        self.0
            .try_send(Request::Queue(note, send))
            .map_err(|_| Error::Unavailable)?;
        receive.await.map_err(|_| Error::Unavailable)?
    }

    pub(super) async fn next(
        &self,
        local: &HostId,
        peer: &HostId,
    ) -> Result<Option<PeerFrame>, Error> {
        let (reply, receive) = oneshot::channel();
        self.0
            .try_send(Request::Next(local.clone(), peer.clone(), reply))
            .map_err(|_| Error::Unavailable)?;
        receive.await.map_err(|_| Error::Unavailable)
    }

    pub(super) async fn resolve(
        &self,
        local: &HostId,
        receipt: MatchedReceipt,
    ) -> Result<Option<bool>, Error> {
        let (reply, receive) = oneshot::channel();
        self.0
            .try_send(Request::Receipt(local.clone(), receipt, reply))
            .map_err(|_| Error::Unavailable)?;
        receive.await.map_err(|_| Error::Unavailable)?
    }
}
