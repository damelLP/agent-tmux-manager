//! v2 seat-list wire semantics and canonical hashing (no I/O).

use super::{Error, MAX_SEATS};
use crate::eventlog::OrgSequence;
use atm_org::{Incarnation, PeerSeats, SeatEntry};
use atm_protocol::{PeerFrame, SeatListEntry, SeatListHead};
use std::collections::BTreeSet;

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| [digit(byte >> 4), digit(byte & 15)])
        .collect()
}

fn digit(nibble: u8) -> char {
    char::from(if nibble < 10 {
        b'0' + nibble
    } else {
        b'a' + nibble - 10
    })
}

pub(super) fn valid_head(head: &SeatListHead) -> bool {
    head.incarnation.parse::<Incarnation>().is_ok()
        && head.version <= OrgSequence::MAX
        && head.digest.len() == 64
        && head
            .digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn head(list: &PeerSeats) -> SeatListHead {
    let incarnation = list.incarnation.to_string();
    let version = list.version;
    let mut sha = openssl::sha::Sha256::new();
    sha.update(format!("atm-seats-1\n{incarnation}\n{version}\n").as_bytes());
    for SeatEntry { name, number } in &list.entries {
        sha.update(format!("{number} {name}\n").as_bytes());
    }
    SeatListHead {
        incarnation,
        version,
        digest: hex(&sha.finish()),
    }
}

pub(super) fn frame(list: &PeerSeats) -> PeerFrame {
    let SeatListHead {
        incarnation,
        version,
        digest,
    } = head(list);
    PeerFrame::Seats {
        incarnation,
        version,
        part: 0,
        parts: 1,
        digest,
        entries: list
            .entries
            .iter()
            .map(|entry| SeatListEntry {
                name: entry.name.to_string(),
                number: entry.number,
            })
            .collect(),
    }
}

pub(super) fn parse(frame: PeerFrame, expected: &Incarnation) -> Result<PeerSeats, Error> {
    let PeerFrame::Seats {
        incarnation,
        version,
        part: 0,
        parts: 1,
        digest,
        entries,
    } = frame
    else {
        return Err(Error::BadFrame);
    };
    let incarnation = incarnation.try_into().map_err(|_| Error::BadFrame)?;
    if &incarnation != expected || version > OrgSequence::MAX || entries.len() > MAX_SEATS {
        return Err(Error::BadFrame);
    }
    let mut previous = 0;
    let mut names = BTreeSet::new();
    let mut list = PeerSeats {
        incarnation,
        version,
        entries: Vec::with_capacity(entries.len()),
    };
    for SeatListEntry { name, number } in entries {
        if number <= previous || number > version || !names.insert(name.clone()) {
            return Err(Error::BadFrame);
        }
        let name = name.parse().map_err(|_| Error::BadFrame)?;
        list.entries.push(SeatEntry { name, number });
        previous = number;
    }
    if previous != version || head(&list).digest != digest {
        return Err(Error::BadFrame);
    }
    Ok(list)
}
