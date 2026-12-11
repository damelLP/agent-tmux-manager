//! Self-update: the owner has `atmd` install one commit of main, and `atmd` puts the old binaries back if the
//! new ones do not come up.
//!
//! Two processes take part. The daemon answers `update.install` (`daemon/update.rs`): it checks who asks and what
//! for, and starts the updater in a systemd user unit of its own, which a restart of the daemon's unit does not
//! stop. The updater is this same installed `atmd`, run with [`RUN_ARG`]: the binaries on disk are replaced by
//! rename, so it keeps running the code it started with, and the rollback is always the old, known code.
//!
//! Everything an update writes is under [`Layout`], in the state folder, which no box can write.

use atm_core::address::Address;
use std::ffi::OsString;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// The first argument of the updater: `atmd --update-run COMMIT STATE REPO [NOTIFY]...`.
pub const RUN_ARG: &str = "--update-run";

/// The systemd user unit the updater runs in. One name for every update, so systemd itself refuses a second
/// updater while one is running.
pub const UNIT: &str = "atm-update";

/// The systemd user unit of the daemon, which an update restarts.
pub const SERVICE: &str = "atmd.service";

/// A full commit id: forty lowercase hex digits. Never a branch, a tag or a short id, which can come to name
/// another commit after the owner said yes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit(String);

impl Commit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Commit {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if text.len() == 40 && text.bytes().all(hex) {
            Ok(Self(text.to_owned()))
        } else {
            Err(
                "give the full commit id: forty lowercase hex digits, not a branch, a tag or a short id"
                    .to_owned(),
            )
        }
    }
}

impl fmt::Display for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where updates keep their files: `<state>/update`, readable and writable by the owner alone.
#[derive(Clone, Debug)]
pub struct Layout {
    dir: PathBuf,
}

impl Layout {
    pub fn new(state: &Path) -> Self {
        Self {
            dir: state.join("update"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the updater writes of its steps for `commit`. A second try of the same commit is added to it.
    pub fn log(&self, commit: &Commit) -> PathBuf {
        self.dir.join("logs").join(format!("{commit}.log"))
    }

    pub fn create(&self) -> io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.dir.join("logs"))
    }

    /// Takes the one lock of all updates, held until the returned file is dropped. `Ok(None)`: an updater holds
    /// it.
    pub fn try_lock(&self) -> io::Result<Option<File>> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join("lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

/// What one run of the updater is to do. It travels as the updater's arguments, each of which the daemon has
/// checked or taken from its own settings: only the commit and the names to tell come from the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub commit: Commit,
    /// The daemon's state folder.
    pub state: PathBuf,
    /// The checkout whose main the commit must be on, from the owner's settings.
    pub repo: PathBuf,
    /// Who is sent the outcome with its reason and log path. The owner is told by the daemon itself.
    pub notify: Vec<Address>,
}

impl Job {
    /// The updater's arguments after the binary, [`RUN_ARG`] first.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args = vec![
            OsString::from(RUN_ARG),
            OsString::from(self.commit.as_str()),
            self.state.clone().into_os_string(),
            self.repo.clone().into_os_string(),
        ];
        args.extend(self.notify.iter().map(|to| OsString::from(to.to_string())));
        args
    }

    /// Reads the arguments that follow [`RUN_ARG`].
    pub fn from_args(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let usage = || format!("usage: atmd {RUN_ARG} COMMIT STATE REPO [NOTIFY]...");
        let text = |arg: OsString| arg.into_string().map_err(|_| usage());
        let folder = |arg: OsString| {
            let path = PathBuf::from(arg);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(usage())
            }
        };
        let commit = text(args.next().ok_or_else(usage)?)?.parse()?;
        let state = folder(args.next().ok_or_else(usage)?)?;
        let repo = folder(args.next().ok_or_else(usage)?)?;
        let notify = args
            .map(|arg| {
                let name = text(arg)?;
                name.parse::<Address>().map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            commit,
            state,
            repo,
            notify,
        })
    }
}

/// Runs the updater: the process the daemon started for one update.
pub fn run(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let job = Job::from_args(args)?;
    Err(format!(
        "cannot install {}: this build starts an update but does not carry the updater yet",
        job.commit
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_a_full_lowercase_commit_id_is_a_commit() {
        assert_eq!(ID.parse::<Commit>().unwrap().as_str(), ID);
        let upper = ID.to_uppercase();
        let long = format!("{ID}0");
        for not in [
            "",
            "main",
            "HEAD",
            "origin/main",
            "0123456",
            "0123456789abcdef0123456789abcdef0123456",
            long.as_str(),
            upper.as_str(),
            "0123456789abcdef0123456789abcdef0123456g",
            " 123456789abcdef0123456789abcdef01234567",
            "-123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(not.parse::<Commit>().is_err(), "{not:?}");
        }
    }

    #[test]
    fn a_job_reads_back_from_its_own_arguments() {
        let job = Job {
            commit: ID.parse().unwrap(),
            state: "/state/of atm".into(),
            repo: "/work/checkout".into(),
            notify: vec![Address::Agent("lead".into()), Address::Person("ada".into())],
        };
        let mut args = job.to_args().into_iter();
        assert_eq!(args.next().unwrap(), RUN_ARG);
        assert_eq!(Job::from_args(args).unwrap(), job);
    }

    #[test]
    fn a_job_is_refused_without_a_full_commit_or_with_relative_folders() {
        let read = |args: &[&str]| Job::from_args(args.iter().map(OsString::from));
        assert!(read(&[ID, "/state", "/repo"]).is_ok());
        assert!(read(&[]).is_err());
        assert!(read(&[ID, "/state"]).is_err());
        assert!(read(&["main", "/state", "/repo"]).is_err());
        assert!(read(&[ID, "state", "/repo"]).is_err());
        assert!(read(&[ID, "/state", "repo"]).is_err());
        assert!(read(&[ID, "/state", "/repo", "bad name"]).is_err());
    }

    #[test]
    fn the_lock_is_held_by_one_holder_at_a_time() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        layout.create().unwrap();
        let held = layout.try_lock().unwrap();
        assert!(held.is_some());
        assert!(layout.try_lock().unwrap().is_none());
        drop(held);
        assert!(layout.try_lock().unwrap().is_some());
    }
}
