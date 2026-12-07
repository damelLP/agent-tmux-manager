//! A write-only ledger of completed turns across all runs.

use crate::turns::Open;
use atm_core::{address::Address, harness::TurnUsage, id::SeatName, registry::Record};
use atm_protocol::Ended;
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const FILE: &str = "turns.jsonl";
const ROTATE_BYTES: u64 = 20_000_000;

#[derive(Serialize)]
pub(crate) struct TurnRecord {
    began: u64,
    ended: u64,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    seat: Option<SeatName>,
    harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<String>,
    how: &'static str,
    #[serde(flatten)]
    usage: TurnUsage,
}

impl TurnRecord {
    pub(crate) fn new(
        record: &Record,
        open: Open,
        ended: u64,
        how: &Ended,
        mut usage: TurnUsage,
    ) -> Self {
        if usage.model.is_none() {
            usage.model.clone_from(&record.model);
        }
        Self {
            began: open.since,
            ended,
            agent: record.id.to_string(),
            seat: record.seat.clone(),
            harness: record.harness.clone(),
            from: open.from,
            message: open.message,
            schedule: open.schedule,
            how: match how {
                Ended::Answered => "answered",
                Ended::Interrupted { .. } => "interrupted",
                Ended::Error { .. } => "error",
                Ended::Stopped => "stopped",
            },
            usage,
        }
    }

    pub(crate) fn append(&self, state: &Path) -> io::Result<()> {
        let mut line = serde_json::to_vec(self)?;
        line.push(b'\n');
        // A single append of the whole line: the daemon's workers share this file.
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(state.join(FILE))?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("turn ledger is not a regular file"));
        }
        file.write_all(&line)
    }
}

/// Called after taking the daemon lock, before any delivery workers are started.
pub(crate) fn rotate(state: &Path) -> io::Result<()> {
    let path = state.join(FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() > ROTATE_BYTES => {
            fs::rename(path, state.join("turns.jsonl.old"))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rotation_replaces_the_previous_old_file_only_above_the_limit() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(FILE);
        let old = dir.path().join("turns.jsonl.old");
        rotate(dir.path()).unwrap();
        fs::write(&old, b"previous").unwrap();
        let file = fs::File::create(&path).unwrap();
        file.set_len(ROTATE_BYTES).unwrap();
        rotate(dir.path()).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"previous");
        assert!(path.exists());
        file.set_len(ROTATE_BYTES + 1).unwrap();
        rotate(dir.path()).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::metadata(&old).unwrap().len(), ROTATE_BYTES + 1);
    }
}
