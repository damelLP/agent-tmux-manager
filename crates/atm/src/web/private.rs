//! State for the web process, separate from ATM state and the mounts given to an agent.

use atm_core::paths::Paths;
use atm_protocol::MeResult;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn require_person(paths: &Paths) -> io::Result<()> {
    // Use atmd's peer identity, just as `atm me` does. Without it we can't distinguish a
    // person from an agent, so refuse before creating or modifying any web state.
    // This CLI guard is advisory: selecting another socket does not grant access to the real
    // daemon, which independently checks peer identity, or to files hidden by the sandbox.
    let caller: MeResult =
        crate::client::call(&paths.socket(), "me", serde_json::json!({}), super::CALL)
            .map_err(|e| e.to_string())
            .and_then(|value| serde_json::from_value(value).map_err(|e| e.to_string()))
            .map_err(|e| io::Error::other(format!("atm web cannot verify caller identity: {e}")))?;
    match caller {
        MeResult::Person { .. } => Ok(()),
        MeResult::Agent { .. } | MeResult::Seat { .. } => {
            Err(io::Error::other("atm web must run outside an agent"))
        }
        MeResult::Check { .. } => Err(io::Error::other(
            "atm web must run outside a schedule check",
        )),
        MeResult::Channel { owner: Some(_), .. } => Err(io::Error::other(
            "atm web must run as the owner, not a channel speaking for the owner",
        )),
        MeResult::Channel { .. } => Err(io::Error::other(
            "atm web must run as the owner: as a channel, leave out its people line",
        )),
    }
}

pub(super) fn state_dir(paths: &Paths) -> io::Result<PathBuf> {
    require_person(paths)?;
    let home = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let home_dir = home("HOME")
        .ok_or_else(|| io::Error::other("atm web needs an absolute HOME"))?
        .canonicalize()?;
    let parent = home("XDG_STATE_HOME").unwrap_or_else(|| home_dir.join(".local/state"));
    fs::create_dir_all(&parent)?;
    let root = parent.canonicalize()?.join("atm-web");
    if root == home_dir || !root.starts_with(&home_dir) {
        return Err(io::Error::other("atm-web must be inside HOME"));
    }
    let atm = paths.root.canonicalize().or_else(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            std::path::absolute(&paths.root)
        } else {
            Err(e)
        }
    })?;
    if root.starts_with(&atm) || atm.starts_with(&root) {
        return Err(io::Error::other("atm-web must be outside ATM state"));
    }
    directory(&root)?;
    Ok(root)
}

pub(super) fn directory(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !owned(&metadata, 0o700) {
        return Err(io::Error::other(format!(
            "{} must be a directory owned by you with mode 0700",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn file(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned(&metadata, 0o600) {
        return Err(io::Error::other(format!(
            "{} must be a regular file owned by you with mode 0600",
            path.display()
        )));
    }
    Ok(file)
}

/// Atomically replace a private state file. Its caller holds the lock for this state.
pub(super) fn replace(
    root: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = tempfile::NamedTempFile::new_in(root)?;
    pending
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    write(pending.as_file_mut())?;
    pending.as_file().sync_all()?;
    pending.persist(root.join(name))?;
    File::open(root)?.sync_all()
}

fn owned(metadata: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid does not take pointers or affect the process.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == mode
}
