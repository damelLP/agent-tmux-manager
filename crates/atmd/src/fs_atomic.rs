//! Atomic replacement of private files in daemon-owned directories.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, |file| file.write_all(bytes))
}

pub(crate) fn write_private_at(path: &Path, bytes: &[u8], modified: SystemTime) -> io::Result<()> {
    replace(path, |file| {
        file.write_all(bytes)?;
        file.set_modified(modified)
    })
}

fn replace(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "private file needs a parent directory",
            )
        })?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    // A stale temporary file is safe to unlink only while no other writer is using it.
    directory.lock()?;
    directory.set_permissions(Permissions::from_mode(0o700))?;

    let tmp = path.with_added_extension("tmp");
    for entry in [path, tmp.as_path()] {
        match fs::symlink_metadata(entry) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("expected a regular file at {}", entry.display()),
                ));
            }
            Ok(_) if entry == tmp => fs::remove_file(entry)?,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    if let Err(e) = write(&mut file)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path))
    {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    directory.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn replaces_stale_temp_privately() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("agent");
        let path = parent.join("record.json");
        write_private(&path, b"one").unwrap();
        fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();
        fs::write(path.with_added_extension("tmp"), b"incomplete").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(
            fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(!path.with_added_extension("tmp").exists());
    }

    #[test]
    fn rejects_a_temporary_symlink_and_preserves_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        fs::write(&path, b"old").unwrap();
        symlink(&path, path.with_added_extension("tmp")).unwrap();
        assert!(write_private(&path, b"new").is_err());
        assert_eq!(fs::read(path).unwrap(), b"old");
    }

    #[test]
    fn cleans_up_partial_write_and_preserves_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        fs::write(&path, b"old").unwrap();
        let result = replace(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("write failed"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(!path.with_added_extension("tmp").exists());
    }
}
