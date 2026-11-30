//! Peer author and provenance. Neither is a local command address.

use crate::{Address, AgentId};
use atm_core::HostId;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Author of a received message. Only local authors can be used as local
/// addresses, e.g. when constructing a direct channel or choosing a recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageAuthor {
    Local(Address),
    Peer { host: HostId, from: AgentId },
}

impl MessageAuthor {
    #[must_use]
    pub fn local(&self) -> Option<&Address> {
        match self {
            Self::Local(address) => Some(address),
            Self::Peer { .. } => None,
        }
    }
}

impl PartialEq<Address> for MessageAuthor {
    fn eq(&self, other: &Address) -> bool {
        self.local() == Some(other)
    }
}

impl fmt::Display for MessageAuthor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(address) => address.fmt(f),
            Self::Peer { host, from } => write!(f, "{host}:{from}"),
        }
    }
}

impl Serialize for MessageAuthor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MessageAuthor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if let Some((host, from)) = raw.split_once(':') {
            Ok(Self::Peer {
                host: host.parse().map_err(de::Error::custom)?,
                from: from.parse().map_err(de::Error::custom)?,
            })
        } else {
            raw.parse().map(Self::Local).map_err(de::Error::custom)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerOrigin {
    pub host: HostId,
    pub from: AgentId,
    pub id: u64,
}

impl PeerOrigin {
    #[must_use]
    pub fn author(&self) -> MessageAuthor {
        MessageAuthor::Peer {
            host: self.host.clone(),
            from: self.from.clone(),
        }
    }
}

/// The sole synced receive fact. It does not name a local sender, post, or
/// instruction to be typed into an editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerMessage {
    pub origin: PeerOrigin,
    pub to: AgentId,
    pub body: String,
}
