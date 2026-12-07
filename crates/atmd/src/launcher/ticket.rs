//! A replacement may outlive atmd before its launch report reaches the registry. Fence the
//! fork with a durable ticket: either cancellation wins and the launcher never starts a child,
//! or its exact session leader is on disk and can be stopped before another attempt.
use crate::{fs_atomic, procid::Held};
use atm_core::{limits::LAUNCHER_WAIT, procid::ProcId};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize, Deserialize)]
pub struct Ticket {
    path: PathBuf,
    serial: u64,
}
#[derive(Default, Serialize, Deserialize)]
struct Entry {
    serial: u64,
    armed: bool,
    launcher: Option<ProcId>,
}

fn change<T>(path: &Path, f: impl FnOnce(&mut Entry) -> io::Result<T>) -> io::Result<T> {
    // This inode is never replaced. The journal itself is atomically renamed and fsynced.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut entry = match fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Entry::default(),
        Err(e) => return Err(e),
    };
    let result = f(&mut entry)?;
    fs_atomic::write_private(path, &serde_json::to_vec(&entry)?)?;
    Ok(result)
}
impl Ticket {
    pub(crate) fn issue(folder: &Path) -> io::Result<Self> {
        let path = folder.join("replacement.json");
        let serial = change(&path, |e| {
            if e.armed {
                return Err(io::Error::other("previous replacement ticket still armed"));
            }
            e.serial = e
                .serial
                .checked_add(1)
                .ok_or_else(|| io::Error::other("launch serial overflow"))?;
            e.armed = true;
            Ok(e.serial)
        })?;
        Ok(Self { path, serial })
    }
    pub(super) fn register(&self, launcher: ProcId) -> io::Result<()> {
        change(&self.path, |e| {
            if !e.armed || e.serial != self.serial || e.launcher.is_some() {
                return Err(io::Error::other("replacement launch cancelled"));
            }
            e.launcher = Some(launcher);
            Ok(())
        })
    }
    /// A registered process is handled by normal cleanup. Reap an *unregistered* replacement
    /// under the fence while it still owns its session; do not signal a reused pid.
    pub(crate) fn revoke(folder: &Path, registered: ProcId) -> io::Result<()> {
        let path = folder.join("replacement.json");
        if !path.try_exists()? {
            return Ok(());
        }
        change(&path, |e| {
            if let Some(id) = e.launcher.filter(|id| *id != registered) {
                if let Some(held) = Held::open(id)? {
                    held.signal(libc::SIGTERM)?;
                    if !held.exited(LAUNCHER_WAIT)? {
                        return Err(io::Error::other("unregistered replacement did not exit"));
                    }
                }
            }
            e.armed = false;
            e.launcher = None;
            Ok(())
        })
    }
}
