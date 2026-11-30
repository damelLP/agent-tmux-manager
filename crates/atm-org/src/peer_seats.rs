//! Durable peer identity and the pure whole-list extension rule.

use crate::{AgentId, ApplyError, IdError};
use atm_core::HostId;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, str::FromStr};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Incarnation(String);

impl FromStr for Incarnation {
    type Err = IdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::try_from(text.to_owned())
    }
}

impl TryFrom<String> for Incarnation {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err(IdError {
                kind: "journal incarnation",
                value,
                rule: "expected 32 lowercase hexadecimal digits",
            })
        }
    }
}

impl fmt::Display for Incarnation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerBound {
    pub host: HostId,
    pub incarnation: Incarnation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSeats {
    pub incarnation: Incarnation,
    pub version: u64,
    pub entries: Vec<SeatEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatEntry {
    pub name: AgentId,
    pub number: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ListUpdate {
    Install,
    AlreadyHeld,
}

impl PeerSeats {
    pub(crate) fn classify(&self, stored: Option<&Self>) -> Result<ListUpdate, ApplyError> {
        if self.entries.len() > 512 {
            return Err(ApplyError::InvalidPeerSeats);
        }
        let mut names = BTreeSet::new();
        let mut previous = 0;
        for entry in &self.entries {
            if entry.number <= previous
                || entry.number > (1 << 53) - 1
                || entry.name.validate().is_err()
                || !names.insert(&entry.name)
            {
                return Err(ApplyError::InvalidPeerSeats);
            }
            previous = entry.number;
        }
        if previous != self.version {
            return Err(ApplyError::InvalidPeerSeats);
        }
        match stored {
            None => Ok(ListUpdate::Install),
            Some(stored) if self.version <= stored.version => stored
                .entries
                .iter()
                .take_while(|entry| entry.number <= self.version)
                .eq(&self.entries)
                .then_some(ListUpdate::AlreadyHeld)
                .ok_or(ApplyError::ConflictingPeerSeats),
            // Strict numbering plus the exact prefix puts every new number
            // above the last stored number (the stored version).
            Some(stored) if self.entries.starts_with(&stored.entries) => Ok(ListUpdate::Install),
            Some(_) => Err(ApplyError::ConflictingPeerSeats),
        }
    }
}
