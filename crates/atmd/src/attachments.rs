//! Copy general attachments outside the routing gate, then publish them with the message.

use crate::images::open_attachment;
use atm_core::{
    id::{AgentId, MessageId},
    message::{Attachment, Message},
    paths::Paths,
};
use std::{
    ffi::CString,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tempfile::TempDir;

/// Bound to the directory actually mounted in this run, not just a path the host could replace.
#[derive(Clone, Debug)]
pub(crate) struct AttachmentRoot {
    path: PathBuf,
    dir: Arc<File>,
}

impl AttachmentRoot {
    pub(crate) fn new(path: PathBuf, dir: File) -> Self {
        Self {
            path,
            dir: Arc::new(dir),
        }
    }

    fn open(&self, path: &Path) -> io::Result<File> {
        if path.components().any(|part| part == Component::ParentDir)
            || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
        {
            return Err(io::Error::other("expected a canonical attachment path"));
        }
        let relative = path.strip_prefix(&self.path).map_err(io::Error::other)?;
        open_beneath(&self.dir, relative).map(|(file, _)| file)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct AttachmentSource<'a>(pub Option<&'a AttachmentRoot>);

impl AttachmentSource<'_> {
    pub(crate) fn open(
        self,
        path: &Path,
        unboxed_error: impl FnOnce(io::Error) -> String,
    ) -> io::Result<File> {
        match self.0 {
            Some(root) => root.open(path).map_err(|_| {
                io::Error::other(
                    "a boxed channel can only attach regular files inside its folder without links",
                )
            }),
            None => open_attachment(path).map_err(|e| io::Error::other(unboxed_error(e))),
        }
    }
}

/// Open a message file for history, using the sending agent's authorized folder as the root.
pub(crate) fn open_under(root: &Path, path: &Path) -> io::Result<(File, u64)> {
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    if !root.is_absolute() {
        return Err(io::Error::other("folder must be absolute"));
    }
    let folder = open_path(
        libc::AT_FDCWD,
        root,
        libc::O_DIRECTORY,
        libc::RESOLVE_NO_SYMLINKS,
    )?;
    open_beneath(&folder, relative)
}

fn open_beneath(folder: &File, relative: &Path) -> io::Result<(File, u64)> {
    let pinned = open_path(
        folder.as_raw_fd(),
        relative,
        0,
        libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS,
    )?;
    let meta = pinned.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    // Open the checked inode, not the user-supplied path, which may now name a different file.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?;
    Ok((file, meta.len()))
}

fn open_path(dir: RawFd, path: &Path, flags: i32, resolve: u64) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is the kernel's zero-initialized struct of u64 fields.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC | flags) as u64;
    how.resolve = resolve;
    // SAFETY: path is NUL-terminated and how is initialized with the size of the Linux ABI struct.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat2 returns a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd as RawFd) })
}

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
    pub(crate) fn copy(
        archive: &Path,
        paths: &[String],
        source: AttachmentSource<'_>,
    ) -> io::Result<Option<Self>> {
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
            let path = Path::new(path);
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| basename(name))
                .ok_or_else(|| {
                    io::Error::other("expected a filename without control characters")
                })?;
            let file = source.open(path, |err| {
                format!("cannot open attachment {}: {err}", position + 1)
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
                media_type: media_type(path).into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boxed_attachment_uses_the_mounted_root_even_after_host_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("folder");
        let original = tmp.path().join("original");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("report.txt");
        fs::write(&path, "mounted payload").unwrap();
        let dir = open_path(
            libc::AT_FDCWD,
            &folder,
            libc::O_DIRECTORY,
            libc::RESOLVE_NO_SYMLINKS,
        )
        .unwrap();
        let root = AttachmentRoot::new(folder.clone(), dir);
        fs::rename(&folder, original).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(&path, "not in the box").unwrap();
        let mut text = String::new();
        root.open(&path).unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "mounted payload");
    }
}
