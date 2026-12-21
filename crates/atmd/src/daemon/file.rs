//! Stream a file explicitly named in stored agent text, within the sender's current folder grants.

use super::{internal, invalid_params, not_found, refused, Caller, Daemon, Reply};
use crate::{attachments::open_under, procid::Held, seats::SeatStore};
use atm_core::{
    address::Address,
    id::{AgentId, SeatName},
    limits::MAX_LINE,
    message::Message,
    paths::expand_tilde,
    sandbox::SandboxConfig,
};
use atm_protocol::{code, HistoryFileLine, HistoryFileParams, WireError};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

pub(super) fn history_file(
    d: &Daemon,
    caller: &Caller,
    params: HistoryFileParams,
    out: &mut Reply,
) -> io::Result<()> {
    if !matches!(caller, Caller::Person(_)) {
        return out.error(refused("only a person can read message files"));
    }
    visible_file(d, params, |_| true, out)
}

/// Authorize against the stored message before checking its sender, text or paths.
pub(super) fn visible_file(
    d: &Daemon,
    params: HistoryFileParams,
    visible: impl FnOnce(&Message) -> bool,
    out: &mut Reply,
) -> io::Result<()> {
    let Some(message) = d.store().get(&params.id).filter(visible) else {
        return out.error(not_found(format!("no message {}", params.id)));
    };
    let Address::Agent(sender) = message.from else {
        return out.error(refused("only an agent message can name a file"));
    };
    let home = &d.config().host_home;
    let path = message_path(&params.path, home);
    let named = message
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("[file] "))
        .find(|line| message_path(line, home).as_os_str() == path.as_os_str());
    let Some(named) = named else {
        return out.error(WireError::new(
            code::FILE_NOT_NAMED,
            "not on that message's [file] line",
        ));
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()).filter(|_| {
        path.is_absolute()
            && !named.ends_with('/')
            && !named.ends_with("/.")
            && !params.path.ends_with('/')
            && !params.path.ends_with("/.")
            && !path.components().any(|part| part == Component::ParentDir)
    }) else {
        return out.error(refused(
            "a message file must have an absolute path without parent steps",
        ));
    };
    let Ok(sender) = sender.parse::<AgentId>() else {
        return out.error(refused("the message has no valid sending agent"));
    };
    // Leave room for the encoded bytes, filename, and reply envelope even with a long request ID.
    if serde_json::to_vec(&out.id)?.len() > MAX_LINE / 2 {
        return out.error(invalid_params("long request id"));
    }
    let state = &d.config().paths.root;
    let Ok(canonical_state) = fs::canonicalize(state) else {
        return out.error(internal("cannot resolve the atm state folder"));
    };
    if path.starts_with(state) || path.starts_with(&canonical_state) {
        return out.error(outside_folders());
    }
    let roots = match sender_roots(d, &sender) {
        Ok(roots) => roots,
        Err(error) => return out.error(error),
    };
    if !roots.iter().any(|root| path.starts_with(root)) {
        return out.error(outside_folders());
    }
    let Some((file, bytes)) = roots.iter().find_map(|root| open_under(root, &path).ok()) else {
        return out.error(refused(
            "cannot open a regular file in the sender's folders without links",
        ));
    };
    out.result(&HistoryFileLine::File {
        name: name.to_owned(),
        bytes,
    })?;
    stream(file, bytes, out)
}

// Only expand the leading `~/`, preserving the rest of the spelling for the exact match.
fn message_path(name: &str, home: &Path) -> PathBuf {
    match name.strip_prefix("~/").filter(|_| home.is_absolute()) {
        Some(rest) => {
            let mut path = home.as_os_str().to_os_string();
            if !home.as_os_str().as_bytes().ends_with(b"/") {
                path.push("/");
            }
            path.push(rest);
            path.into()
        }
        None => PathBuf::from(name),
    }
}

fn outside_folders() -> WireError {
    WireError::new(code::FILE_OUTSIDE_FOLDERS, "outside the sender's folders")
}

fn sender_roots(d: &Daemon, sender: &AgentId) -> Result<Vec<PathBuf>, WireError> {
    let registry_error = |_| internal("cannot check the sending agent's run");
    if let Some(record) = d.registry().get(sender).map_err(registry_error)? {
        if Held::open(record.launcher)
            .map_err(registry_error)?
            .is_some()
        {
            if record.unboxed {
                // An unboxed run has no effective sandbox grants. Still honor only its configured folders.
                return Ok(configured_roots(d, Some(record.dir), record.sandbox));
            }
            return Ok(std::iter::once(record.dir)
                .chain(record.grants.readable)
                .chain(record.grants.writable)
                .collect());
        }
    }
    // Seats run under their own name. A throwaway that has gone has no config to fall back to.
    let seats = SeatStore::new(d.config().paths.clone());
    let cfg = seats
        .load_config(&SeatName::from(sender))
        .map_err(|_| refused("the sending agent has no readable seat configuration"))?;
    Ok(configured_roots(d, cfg.dir, cfg.sandbox))
}

fn configured_roots(d: &Daemon, dir: Option<PathBuf>, grants: SandboxConfig) -> Vec<PathBuf> {
    let home = &d.config().host_home;
    dir.into_iter()
        .chain(grants.ro)
        .chain(grants.rw)
        .map(|root| expand_tilde(&root, home))
        .collect()
}

fn stream(file: File, bytes: u64, out: &mut Reply) -> io::Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    // A concurrent append cannot add bytes beyond the size announced in the header.
    let mut file = file.take(bytes);
    let mut buf = vec![0; MAX_LINE / 4];
    while file.limit() != 0 {
        let read = match file.read(&mut buf) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file shrank")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let chunk = buf
            .get(..read)
            .ok_or_else(|| io::Error::other("invalid read count"))?;
        out.result(&HistoryFileLine::Chunk(STANDARD.encode(chunk)))?;
    }
    Ok(())
}
