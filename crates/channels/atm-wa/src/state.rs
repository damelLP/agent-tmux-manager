use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};

pub fn create_state_dir(dir: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("create state_dir"),
    }
    check_state_dir(dir)
}

pub fn check_state_dir(dir: &Path) -> Result<()> {
    let metadata = fs::metadata(dir).context("read state_dir permissions")?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o777 == 0o700,
        "state_dir must be a directory with permissions 0700"
    );
    Ok(())
}

// Only held for synchronous config/cursor updates, never during a network send.
pub fn lock_routes(state_dir: &Path) -> Result<Option<File>> {
    let lock = match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state_dir.join("routes.lock"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open routes lock"),
    };
    lock.lock().context("lock WhatsApp routes")?;
    Ok(Some(lock))
}

/// Called under the route lock when preparing or opening a person's route.
/// With a keep path, retire other bindings, including ones changed while stopped.
pub fn clear_cursors(dir: &Path, name: &str, keep: Option<&Path>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let prefix = format!("history.{name}.");
    let mut removed = false;
    for entry in entries {
        let entry = entry?;
        let file = entry.file_name();
        let number = file
            .to_str()
            .and_then(|file| file.strip_prefix(&prefix))
            .and_then(|file| file.strip_suffix(".cursor"))
            .map(|key| key.split_once('@').map_or(key, |(number, _)| number));
        // A name can contain dots, so a matching prefix alone isn't enough.
        if number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            && keep != Some(entry.path().as_path())
        {
            fs::remove_file(entry.path())?;
            removed = true;
        }
    }
    if removed {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .context("state file has no parent directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
