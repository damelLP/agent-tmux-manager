//! Private receive seam for transport-level tests, never used by the daemon.

use crate::peer_transport::MAX_IO;
use atm_core::HostId;
use atm_org::{AgentId, MessageId, PeerMessage};
use atm_protocol::PeerFrame;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn key(fact: &PeerMessage) -> (String, u64) {
    (fact.origin.host.to_string(), fact.origin.id)
}

fn project(fact: &PeerMessage, local_id: u64) -> Value {
    json!({
        "message_id": MessageId::new(local_id),
        "origin": fact.origin,
        "content": {
            "from": fact.origin.author(),
            "to": fact.to,
            "kind": "note",
            "body": fact.body,
        }
    })
}

/// Private append/replay rig. It uses a real synced log so only a durable fact
/// can release a positive proof. Production uses the organisation writer.
pub(super) struct Inbox {
    log: crate::eventlog::EventLog,
    facts: BTreeMap<(String, u64), (u64, PeerMessage)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Receipt {
    New(u64),
    Duplicate(u64),
    Rejected,
}

impl Receipt {
    pub(super) fn accepted(&self) -> bool {
        !matches!(self, Self::Rejected)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error(transparent)]
    Log(#[from] crate::eventlog::EventLogError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("unexpected inbox replay fact at sequence {0}")]
    Replay(u64),
    #[error("inbox replay thread failed: {0}")]
    Thread(#[from] std::io::Error),
    #[error("inbox replay unavailable")]
    Unavailable,
}

impl Error {
    pub(super) fn is_locked(&self) -> bool {
        matches!(self, Self::Log(crate::eventlog::EventLogError::Locked(_)))
    }
}

impl Inbox {
    pub(super) async fn open(root: std::path::PathBuf) -> Result<Self, Error> {
        use crate::eventlog::{read_from, EventLog, Stream};
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("peer-inbox-fixture".into())
            .spawn(move || {
                let load = || {
                    let log = EventLog::open(&root, Stream::Events)?;
                    let mut inbox = Self {
                        log,
                        facts: BTreeMap::new(),
                    };
                    for row in read_from(&root, Stream::Events, 0) {
                        let row = row?;
                        if row.kind != "peer.received" || row.seq == 0 {
                            return Err(Error::Replay(row.seq));
                        }
                        let fact: PeerMessage = serde_json::from_value(row.body)?;
                        if inbox.facts.insert(key(&fact), (row.seq, fact)).is_some() {
                            return Err(Error::Replay(row.seq));
                        }
                    }
                    Ok(inbox)
                };
                let _ = send.send(load());
            })?;
        tokio::time::timeout(super::SETUP, receive)
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?
    }

    pub(super) async fn accept(
        &mut self,
        peer: &HostId,
        frame: PeerFrame,
        seat: impl FnOnce(&AgentId) -> bool,
    ) -> Result<Receipt, Error> {
        // Unlike a real bounded stream, this test seam takes decoded frames.
        if serde_json::to_vec(&frame)?.len() >= MAX_IO {
            return Ok(Receipt::Rejected);
        }
        let Some(fact) = super::mail::decode(peer, frame) else {
            return Ok(Receipt::Rejected);
        };
        let key = key(&fact);
        if let Some((id, prior)) = self.facts.get(&key) {
            return Ok(if prior == &fact {
                Receipt::Duplicate(*id)
            } else {
                Receipt::Rejected
            });
        }
        if !seat(&fact.to) {
            return Ok(Receipt::Rejected);
        }
        let id = self
            .log
            .append(
                chrono::Utc::now(),
                "peer.received",
                serde_json::to_value(&fact)?,
            )
            .await?;
        self.facts.insert(key, (id, fact));
        Ok(Receipt::New(id))
    }

    pub(super) fn notes_for<'a>(&'a self, seat: &'a AgentId) -> impl Iterator<Item = Value> + 'a {
        self.facts
            .values()
            .filter(move |(_, fact)| &fact.to == seat)
            .map(|(id, fact)| project(fact, *id))
    }
}
