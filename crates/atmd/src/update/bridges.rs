//! Plans bridge builds from the private snapshot, never from the checkout a seat can write.

use super::run::{Step, BINARIES};
use crate::{daemon::UpdateChannel, seats::SeatStore};
use atm_core::{
    id::ValidId,
    paths::{expand_tilde, Paths},
};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub(super) struct Bridge {
    pub name: ValidId,
    pub source: PathBuf,
    pub live: PathBuf,
}

pub(super) fn plan(
    paths: &Paths,
    src: &Path,
    install: &Path,
    config: Vec<UpdateChannel>,
) -> Step<Vec<Bridge>> {
    let state = paths
        .root
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let mut bridges = Vec::new();
    let mut claims: BTreeSet<_> = BINARIES
        .into_iter()
        .map(|name| install.join(name))
        .collect();
    // A configured opt-out must not be changed through a second name for the same command.
    for channel in config.iter().filter(|channel| channel.build.is_none()) {
        if let Some(resolved) = command_entry(&channel.command) {
            claims.insert(resolved);
        }
        if let Ok(target) = channel.command.canonicalize() {
            claims.insert(target);
        }
    }
    for channel in config {
        let Some(build) = &channel.build else {
            continue;
        };
        let live = destination(&channel, &state)?;
        if !claims.insert(live.clone()) {
            return Err(format!(
                "channel '{}': build command is shared with another installed binary",
                channel.name
            ));
        }
        let source = checkout_crate(src, build)
            .map_err(|why| format!("channel '{}': {why}", channel.name))?;
        bridges.push(Bridge {
            name: channel.name,
            source,
            live,
        });
    }
    Ok(bridges)
}

/// Resolve ancestors, not the file being replaced. Replacing a final symlink would change the
/// command's meaning, and replacing its target could overwrite an unrelated executable.
fn command_entry(path: &Path) -> Option<PathBuf> {
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

fn destination(channel: &UpdateChannel, state: &Path) -> Step<PathBuf> {
    let bad = |why| format!("channel '{}': {why}", channel.name);
    let live = command_entry(&channel.command)
        .ok_or_else(|| bad("cannot resolve the build command's parent folder"))?;
    if live.starts_with(state) {
        return Err(bad("build command cannot be inside the atm state folder"));
    }
    // An alias in a writable folder could be repointed to a different unboxed program even
    // when its current target is in a protected directory.
    if live != channel.command {
        return Err(bad("build command must not pass through a symlink"));
    }
    let parent = live
        .parent()
        .ok_or_else(|| bad("build command needs a parent folder"))?;
    let meta = parent
        .metadata()
        .map_err(|_| bad("cannot read the build command's parent folder"))?;
    if !meta.is_dir() || meta.permissions().mode() & 0o022 != 0 {
        return Err(bad(
            "build command's parent must be a directory not writable by group or others",
        ));
    }
    match fs::symlink_metadata(&live) {
        Ok(meta) if meta.is_file() => Ok(live),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(live),
        _ => Err(bad("build command must be a regular file or not exist yet")),
    }
}

fn checkout_crate(src: &Path, build: &Path) -> Step<PathBuf> {
    let src = src.canonicalize().map_err(|error| error.to_string())?;
    let channels = src.join("crates/channels");
    let source = src.join(build);
    let source = source
        .canonicalize()
        .map_err(|_| "build crate does not exist in the fetched commit".to_owned())?;
    if !source.is_dir() || !source.starts_with(&channels) || source == channels {
        return Err(
            "build crate must resolve below crates/channels/ in the fetched commit".to_owned(),
        );
    }
    for name in ["Cargo.toml", "Cargo.lock"] {
        let file = source.join(name);
        if !file
            .canonicalize()
            .is_ok_and(|path| path.starts_with(&src) && path.is_file())
        {
            return Err(format!("build crate needs {name} in the fetched commit"));
        }
    }
    // A checked-in link is allowed only if its destination stays in the same snapshot.
    let mut pending = vec![source.clone()];
    let mut seen = BTreeSet::new();
    while let Some(dir) = pending.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let kind = entry.file_type().map_err(|error| error.to_string())?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                let path = entry.path().canonicalize().ok().filter(|path| path.starts_with(&src))
                    .ok_or_else(|| format!("build crate has a broken link or a link outside the fetched commit ({})", entry.path().display()))?;
                if path.is_dir() {
                    pending.push(path);
                }
            }
        }
    }
    Ok(source)
}

/// Check saved seats' working folders and writable grants. Canonicalize both sides so an
/// alias in a grant cannot hide that it covers a bridge command.
pub(super) fn check_saved_grants(paths: &Paths, home: &Path, bridges: &[Bridge]) -> Step {
    if bridges.is_empty() {
        return Ok(());
    }
    let store = SeatStore::new(paths.clone());
    for name in store
        .list_names()
        .map_err(|_| "cannot list seats for channel destinations".to_owned())?
    {
        let cfg = store
            .load_config(&name)
            .map_err(|_| format!("cannot check seat '{name}' grants for channel destinations"))?;
        let writable = cfg
            .sandbox
            .rw
            .iter()
            .chain(&cfg.dir)
            .filter_map(|path| expand_tilde(path, home).canonicalize().ok());
        for path in writable {
            if let Some(bridge) = bridges.iter().find(|bridge| bridge.live.starts_with(&path)) {
                return Err(format!(
                    "channel '{}': build command is in a seat's writable paths",
                    bridge.name
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn artifact(stage: &Path, name: &ValidId) -> Step<PathBuf> {
    let bad = || format!("channel '{name}': build must produce exactly one executable");
    let mut files = fs::read_dir(stage.join("bin")).map_err(|_| bad())?;
    let only = files.next().and_then(Result::ok).ok_or_else(bad)?;
    if files.next().is_some()
        || !only
            .path()
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    {
        return Err(bad());
    }
    Ok(only.path())
}
