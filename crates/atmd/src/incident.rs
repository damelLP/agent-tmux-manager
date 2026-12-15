//! Private incident metadata; not part of the message wire format.

use atm_core::id::SeatName;
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    HeldDelivery,
    UnnoticedStop,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) struct Incident {
    pub at: u64,
    pub seat: SeatName,
    pub kind: Kind,
}

/// Stops without a notice have no message to attach metadata to. Keep only the incident,
/// using atomic replacement so the health reader always sees complete records.
pub(crate) struct Stops {
    path: PathBuf,
    writer: Mutex<()>,
}

impl Stops {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            path: root.join("unnoticed-stops.json"),
            writer: Mutex::default(),
        }
    }

    pub(crate) fn times(&self) -> io::Result<Vec<u64>> {
        Ok(self.read()?.into_iter().map(|event| event.at).collect())
    }

    pub(crate) fn record(&self, seat: SeatName, at: u64) -> io::Result<()> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let mut events = self.read()?;
        events.push(Incident {
            at,
            seat,
            kind: Kind::UnnoticedStop,
        });
        crate::fs_atomic::write_private(&self.path, &serde_json::to_vec(&events)?)
    }

    fn read(&self) -> io::Result<Vec<Incident>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other(
                "unnoticed stops are not in a regular file",
            ));
        }
        Ok(serde_json::from_reader(io::BufReader::new(file))?)
    }
}
