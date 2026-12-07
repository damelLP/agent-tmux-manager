//! How far each person has been shown each of their conversations, so every surface agrees on what is unseen. Kept
//! in `<state>/seen.json`.

use atm_core::id::MessageId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
struct Positions {
    /// The newest message stored when positions were first kept. Every conversation starts there, so what came
    /// before is not counted as unseen.
    start: u64,
    /// Per person's login, per conversation (the other party's address): the newest message number shown.
    people: BTreeMap<String, BTreeMap<String, u64>>,
}

pub struct Seen {
    path: PathBuf,
    positions: Mutex<Positions>,
    /// Counts the moves, so a reader knows when what it worked out from the positions is out of date.
    moves: AtomicU64,
}

impl Seen {
    /// Reads the positions, or starts them at message `last` when there are none yet.
    pub fn open(path: PathBuf, last: u64) -> io::Result<Seen> {
        let positions = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let positions = Positions {
                    start: last,
                    people: BTreeMap::new(),
                };
                save(&path, &positions)?;
                positions
            }
            Err(error) => return Err(error),
        };
        Ok(Seen {
            path,
            positions: Mutex::new(positions),
            moves: AtomicU64::new(0),
        })
    }

    /// `login` has been shown a conversation: a person atmd knows.
    pub fn knows(&self, login: &str) -> bool {
        self.lock().people.contains_key(login)
    }

    pub fn version(&self) -> u64 {
        self.moves.load(Ordering::Relaxed)
    }

    /// The newest message number `login` has been shown in their conversation `with`.
    pub fn at(&self, login: &str, with: &str) -> u64 {
        let positions = self.lock();
        positions
            .people
            .get(login)
            .and_then(|conversations| conversations.get(with))
            .copied()
            .unwrap_or(positions.start)
    }

    /// `login` has been shown `with` up to message `number`. Moves forward only; false: it was no further.
    pub fn mark(&self, login: &str, with: &str, id: MessageId) -> io::Result<bool> {
        let number = id.number();
        let mut positions = self.lock();
        let mut moved = positions.clone();
        let start = moved.start;
        let at = moved
            .people
            .entry(login.to_owned())
            .or_default()
            .entry(with.to_owned())
            .or_insert(start);
        if number <= *at {
            return Ok(false);
        }
        *at = number;
        // Kept only once saved, so what is shown never runs ahead of what a restart would read.
        save(&self.path, &moved)?;
        *positions = moved;
        self.moves.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Positions> {
        self.positions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whole or not at all, private like the message store.
fn save(path: &Path, positions: &Positions) -> io::Result<()> {
    crate::fs_atomic::write_private(path, &serde_json::to_vec(positions)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_start_at_the_last_message_move_forward_and_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let seen = Seen::open(path.clone(), 40).unwrap();
        assert_eq!(seen.at("ada", "chief"), 40);
        assert!(!seen
            .mark("ada", "chief", MessageId::new(39).unwrap())
            .unwrap());
        assert!(seen
            .mark("ada", "chief", MessageId::new(45).unwrap())
            .unwrap());
        assert!(!seen
            .mark("ada", "chief", MessageId::new(44).unwrap())
            .unwrap());
        assert_eq!(seen.at("ada", "chief"), 45);
        assert_eq!(seen.at("ada", "u1"), 40);
        assert_eq!(seen.at("ana", "chief"), 40);

        // A later start keeps them, and does not move the start.
        let seen = Seen::open(path, 90).unwrap();
        assert_eq!(seen.at("ada", "chief"), 45);
        assert_eq!(seen.at("ada", "u1"), 40);
    }
}
