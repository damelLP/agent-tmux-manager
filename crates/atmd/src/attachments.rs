//! Copy general attachments outside the routing gate, then publish them with the message.

use crate::images::open_attachment;
use atm_core::{
    id::{AgentId, MessageId},
    message::{Attachment, Message},
    paths::Paths,
};
use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub(crate) struct Staged {
    dir: TempDir,
    pub files: Vec<Attachment>,
}

fn folder(id: MessageId) -> String {
    format!("files-{id}")
}

fn slot(position: usize) -> String {
    (position + 1).to_string()
}

fn basename(name: &str) -> bool {
    !name.chars().any(char::is_control)
        && Path::new(name).file_name().and_then(|n| n.to_str()) == Some(name)
}

impl Staged {
    pub(crate) fn copy(archive: &Path, paths: &[String]) -> io::Result<Option<Self>> {
        if paths.is_empty() {
            return Ok(None);
        }
        let dir = tempfile::Builder::new()
            .prefix(".incoming-")
            .tempdir_in(archive)?;
        let content = dir.path().join("files");
        fs::create_dir(&content)?;
        let mut files = Vec::with_capacity(paths.len());
        for (position, path) in paths.iter().enumerate() {
            let source = Path::new(path);
            let name = source
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| basename(name))
                .ok_or_else(|| {
                    io::Error::other("expected a filename without control characters")
                })?;
            let file = open_attachment(source).map_err(|err| {
                io::Error::other(format!("cannot open attachment {}: {err}", position + 1))
            })?;
            let bytes = file.metadata()?.len();
            let dest = content.join(slot(position));
            fs::create_dir(&dest)?;
            let mut saved = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dest.join(name))?;
            // Keep memory bounded and do not follow a growing file past its initial length.
            if io::copy(&mut file.take(bytes), &mut saved)? != bytes {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "attachment shrank while copying",
                ));
            }
            saved.sync_all()?;
            File::open(&dest)?.sync_all()?;
            files.push(Attachment {
                name: name.to_owned(),
                media_type: media_type(source).into(),
                bytes,
            });
        }
        File::open(&content)?.sync_all()?;
        Ok(Some(Self { dir, files }))
    }

    /// A crash before the log append can leave an unreferenced directory at the next id.
    pub(crate) fn publish(&self, archive: &Path, id: MessageId) -> io::Result<()> {
        let dest = archive.join(folder(id));
        match fs::remove_dir_all(&dest) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        fs::rename(self.dir.path().join("files"), &dest)?;
        if let Err(error) = File::open(archive).and_then(|dir| dir.sync_all()) {
            discard(archive, id);
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn discard(archive: &Path, id: MessageId) {
    let _ = fs::remove_dir_all(archive.join(folder(id)));
}

fn media_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("txt" | "log") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("html" | "htm") => "text/html",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("pdf") => "application/pdf",
        Some("xml") => "application/xml",
        Some("yaml" | "yml") => "application/yaml",
        Some("toml") => "application/toml",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

fn path(root: &Path, id: MessageId, position: usize, name: &str) -> PathBuf {
    root.join(folder(id)).join(slot(position)).join(name)
}

pub(crate) fn lines(root: &Path, id: MessageId, files: &[Attachment]) -> String {
    let mut body = String::new();
    for (position, file) in files.iter().enumerate() {
        let dest = path(root, id, position, &file.name);
        let _ = write!(
            body,
            "\n[file] {} ({} bytes, {}) saved to {}",
            file.name,
            file.bytes,
            file.media_type,
            dest.display()
        );
    }
    body
}

/// Install the archive's inodes in this run's read-only mount before showing their names.
pub(crate) fn expose(paths: &Paths, who: &AgentId, message: &Message) -> io::Result<()> {
    let archive = paths.message_images();
    let inbox = paths.image_inbox(who);
    for (position, file) in message.files.iter().enumerate() {
        if !basename(&file.name) {
            return Err(io::Error::other("invalid stored filename"));
        }
        let stored = path(&archive, message.id, position, &file.name);
        let shown = path(&inbox, message.id, position, &file.name);
        fs::create_dir_all(
            shown
                .parent()
                .ok_or_else(|| io::Error::other("missing attachment folder"))?,
        )?;
        match fs::hard_link(stored, shown) {
            Ok(()) => (),
            // The same message may be delivered again to the same run.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The stored body uses the box path. An unboxed recipient reads directly from the archive instead.
pub(crate) fn unboxed_body(paths: &Paths, message: &Message) -> io::Result<String> {
    let suffix = lines(
        Path::new(atm_sandbox::BOX_IMAGES),
        message.id,
        &message.files,
    );
    let text = message
        .body
        .strip_suffix(&suffix)
        .ok_or_else(|| io::Error::other("attachment lines are missing from the stored message"))?;
    let archive = std::path::absolute(paths.message_images())?;
    Ok(format!(
        "{text}{}",
        lines(&archive, message.id, &message.files)
    ))
}
