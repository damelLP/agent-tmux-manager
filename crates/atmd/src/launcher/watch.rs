//! Watches the host parent directories of locked sandbox mount points with `inotify` and
//! re-verifies `(dev, ino)` after `bwrap` finishes mounting so a host rename over a locked file
//! cannot silently leave a running box with writable access to the replacement.
//!
//! Residual race: `inotify` is delivered asynchronously after the host `rename()` completes.
//! Between the kernel detaching the child mount on the host rename and `atm-launcher` waking from
//! `poll()` and delivering `SIGKILL`, there is a brief scheduling window (typically microseconds,
//! longer under heavy CPU load) in which a box polling that path could write to the replacement
//! file. `atm-launcher` therefore records the killed run and detached path in `lock-kill.json` so
//! `atmd` always notifies the owner to inspect the file before running unboxed.

use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One host path whose mount point inside the box sits below a host-writable bind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchLock {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

/// Directory-entry lifecycle events on a watched parent directory. Omitting `IN_CREATE`,
/// `IN_MODIFY` and `IN_CLOSE_WRITE` avoids queue noise from sibling writes (such as token
/// refreshes and session files) while catching every rename, unlink, rmdir, or parent move
/// that can detach a child mount.
const WATCH_MASK: u32 = libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW;

/// Why the lock watch tripped and stopped the box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Detach {
    /// A watched lock path was replaced, moved away, or deleted in its parent directory.
    Replaced { path: PathBuf, mask: u32 },
    /// A watched parent directory was itself removed, moved, unmounted, or dropped by the kernel.
    ParentLost { dir: Option<PathBuf>, mask: u32 },
    /// Post-mount inode/path verification found a lock missing, swapped, or turned into a symlink.
    Mismatch { path: PathBuf, why: String },
    /// The kernel `inotify` queue overflowed; events may have been lost, so fail closed.
    Overflow,
    /// Unexpected watcher I/O or protocol failure; fail closed rather than running unwatched.
    WatchError(String),
}

impl Detach {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::Replaced { path, .. } | Self::Mismatch { path, .. } => Some(path.as_path()),
            Self::ParentLost { dir, .. } => dir.as_deref(),
            Self::Overflow | Self::WatchError(_) => None,
        }
    }
}

impl fmt::Display for Detach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Replaced { path, mask } => {
                let kind = if mask & libc::IN_MOVED_TO != 0 {
                    "replaced by rename"
                } else if mask & libc::IN_MOVED_FROM != 0 {
                    "moved away"
                } else {
                    "removed"
                };
                write!(f, "{} was {kind}", path.display())
            }
            Self::ParentLost {
                dir: Some(dir),
                mask,
            } => {
                let kind = if mask & libc::IN_MOVE_SELF != 0 {
                    "moved"
                } else if mask & libc::IN_DELETE_SELF != 0 {
                    "removed"
                } else if mask & libc::IN_UNMOUNT != 0 {
                    "unmounted"
                } else {
                    "lost its watch"
                };
                write!(f, "watched folder {} {kind}", dir.display())
            }
            Self::ParentLost { dir: None, .. } => {
                write!(f, "a watched folder was removed or lost its watch")
            }
            Self::Mismatch { path, why } => write!(f, "{} {why}", path.display()),
            Self::Overflow => write!(f, "inotify event queue overflowed"),
            Self::WatchError(why) => write!(f, "lock watcher error: {why}"),
        }
    }
}

/// Aligned buffer for reading `inotify_event` records without alignment assumptions.
#[repr(C, align(8))]
struct EventBuf([u8; 8192]);

struct WatchedParent {
    dir: PathBuf,
    entries: HashMap<OsString, PathBuf>,
}

/// Active `inotify` watch over the parent directories of every [`WatchLock`].
pub(crate) struct LockWatch {
    fd: OwnedFd,
    parents: HashMap<i32, WatchedParent>,
    locks: Vec<WatchLock>,
}

impl LockWatch {
    /// Arms `inotify` watches on every unique parent directory of `locks`. Returns `Ok(None)`
    /// when `locks` is empty; fails closed on any invalid path or kernel watch error.
    pub(crate) fn arm(locks: &[WatchLock]) -> Result<Option<Self>, String> {
        if locks.is_empty() {
            return Ok(None);
        }
        // Group locks by parent directory while verifying path shape and inode consistency.
        let mut by_parent: Vec<(PathBuf, Vec<(OsString, PathBuf)>)> = Vec::new();
        let mut parent_index: HashMap<PathBuf, usize> = HashMap::new();
        let mut seen_paths: HashMap<PathBuf, (u64, u64)> = HashMap::new();
        let mut unique_locks: Vec<WatchLock> = Vec::with_capacity(locks.len());

        for lock in locks {
            if !lock.path.is_absolute() {
                return Err(format!(
                    "watch lock path is not absolute: {}",
                    lock.path.display()
                ));
            }
            let Some(parent) = lock.path.parent() else {
                return Err(format!(
                    "watch lock path has no parent: {}",
                    lock.path.display()
                ));
            };
            let Some(name) = lock.path.file_name() else {
                return Err(format!(
                    "watch lock path has no file name: {}",
                    lock.path.display()
                ));
            };
            if let Some(&prev) = seen_paths.get(&lock.path) {
                if prev != (lock.dev, lock.ino) {
                    return Err(format!(
                        "conflicting watch lock inode for {}",
                        lock.path.display()
                    ));
                }
                continue;
            }
            seen_paths.insert(lock.path.clone(), (lock.dev, lock.ino));
            unique_locks.push(lock.clone());

            let idx = if let Some(&idx) = parent_index.get(parent) {
                idx
            } else {
                let idx = by_parent.len();
                parent_index.insert(parent.to_path_buf(), idx);
                by_parent.push((parent.to_path_buf(), Vec::new()));
                idx
            };
            if let Some((_, entries)) = by_parent.get_mut(idx) {
                entries.push((name.to_os_string(), lock.path.clone()));
            }
        }

        // SAFETY: `inotify_init1` takes only flag bits and returns a fresh fd or -1.
        let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(format!(
                "cannot initialize inotify lock watch: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `raw_fd` was just returned by `inotify_init1`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut parents: HashMap<i32, WatchedParent> = HashMap::with_capacity(by_parent.len());
        for (dir, entries) in by_parent {
            let c_dir = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| format!("watch parent contains NUL byte: {}", dir.display()))?;
            // SAFETY: `fd` is a valid inotify fd and `c_dir` is a valid NUL-terminated string.
            let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), WATCH_MASK) };
            if wd < 0 {
                return Err(format!(
                    "cannot watch locked folder {}: {}",
                    dir.display(),
                    io::Error::last_os_error()
                ));
            }
            let entry = parents.entry(wd).or_insert_with(|| WatchedParent {
                dir,
                entries: HashMap::new(),
            });
            for (name, full) in entries {
                entry.entries.insert(name, full);
            }
        }

        Ok(Some(Self {
            fd,
            parents,
            locks: unique_locks,
        }))
    }

    pub(crate) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Drains all queued `inotify` events without blocking. Returns `Err(Detach)` on the first
    /// event affecting a watched lock, a watched parent, queue overflow, or watcher error.
    pub(crate) fn drain_check(&self) -> Result<(), Detach> {
        let mut buf = EventBuf([0u8; 8192]);
        loop {
            // SAFETY: `self.fd` is a valid non-blocking inotify fd and `buf.0` is writable.
            let n =
                unsafe { libc::read(self.fd.as_raw_fd(), buf.0.as_mut_ptr().cast(), buf.0.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(());
                }
                return Err(Detach::WatchError(format!("inotify read failed: {err}")));
            }
            if n == 0 {
                return Err(Detach::WatchError("unexpected EOF on inotify fd".into()));
            }
            let Ok(len) = usize::try_from(n) else {
                return Err(Detach::WatchError("invalid inotify read length".into()));
            };
            let Some(bytes) = buf.0.get(..len) else {
                return Err(Detach::WatchError("inotify read exceeded buffer".into()));
            };
            parse_events(bytes, &self.parents)?;
        }
    }

    /// Re-verifies every watched lock via `O_PATH | O_NOFOLLOW`, `/proc/self/fd`, and `(dev, ino)`.
    /// Called after `bwrap` reports mounts complete (while paused on `--block-fd`), closing the
    /// gap between `atm-sandbox::prepare` and `inotify` arming as well as during mount setup.
    pub(crate) fn verify_all(&self) -> Result<(), Detach> {
        for lock in &self.locks {
            verify_one(lock)?;
        }
        Ok(())
    }
}

fn verify_one(lock: &WatchLock) -> Result<(), Detach> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(&lock.path)
        .map_err(|err| Detach::Mismatch {
            path: lock.path.clone(),
            why: format!("cannot open after mount: {err}"),
        })?;
    let meta = file.metadata().map_err(|err| Detach::Mismatch {
        path: lock.path.clone(),
        why: format!("cannot stat after mount: {err}"),
    })?;
    if meta.file_type().is_symlink() {
        return Err(Detach::Mismatch {
            path: lock.path.clone(),
            why: "became a symlink".into(),
        });
    }
    let at = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|err| {
        Detach::Mismatch {
            path: lock.path.clone(),
            why: format!("cannot verify canonical path after mount: {err}"),
        }
    })?;
    if at != lock.path {
        return Err(Detach::Mismatch {
            path: lock.path.clone(),
            why: format!("moved to {}", at.display()),
        });
    }
    if meta.dev() != lock.dev || meta.ino() != lock.ino {
        return Err(Detach::Mismatch {
            path: lock.path.clone(),
            why: "was replaced (inode changed)".into(),
        });
    }
    Ok(())
}

fn parse_events(bytes: &[u8], parents: &HashMap<i32, WatchedParent>) -> Result<(), Detach> {
    const HDR: usize = std::mem::size_of::<libc::inotify_event>();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let Some(name_start) = offset.checked_add(HDR) else {
            return Err(Detach::WatchError("inotify header offset overflow".into()));
        };
        let Some(hdr_bytes) = bytes.get(offset..name_start) else {
            return Err(Detach::WatchError("truncated inotify header".into()));
        };
        // SAFETY: `hdr_bytes` has exact length `size_of::<libc::inotify_event>()`, and
        // `inotify_event` is a plain C struct with no invalid bit patterns.
        let ev: libc::inotify_event =
            unsafe { std::ptr::read_unaligned(hdr_bytes.as_ptr().cast::<libc::inotify_event>()) };
        let name_len = ev.len as usize;
        let Some(next) = name_start.checked_add(name_len) else {
            return Err(Detach::WatchError("inotify name offset overflow".into()));
        };
        let Some(raw_name) = bytes.get(name_start..next) else {
            return Err(Detach::WatchError("truncated inotify event name".into()));
        };
        offset = next;

        if ev.mask & libc::IN_Q_OVERFLOW != 0 {
            return Err(Detach::Overflow);
        }
        if ev.mask
            & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED | libc::IN_UNMOUNT)
            != 0
        {
            let dir = parents.get(&ev.wd).map(|p| p.dir.clone());
            return Err(Detach::ParentLost { dir, mask: ev.mask });
        }
        if ev.mask & (libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE) != 0 {
            let Some(parent) = parents.get(&ev.wd) else {
                return Err(Detach::WatchError(format!(
                    "event for unknown watch descriptor {}",
                    ev.wd
                )));
            };
            let name_bytes = raw_name.split(|&b| b == 0).next().unwrap_or(&[]);
            let name = OsStr::from_bytes(name_bytes);
            if let Some(full_path) = parent.entries.get(name) {
                return Err(Detach::Replaced {
                    path: full_path.clone(),
                    mask: ev.mask,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )]

    use super::*;
    use std::os::unix::fs::symlink;

    fn encode_event(wd: i32, mask: u32, name: &[u8]) -> Vec<u8> {
        let mut padded = name.to_vec();
        if !padded.is_empty() {
            padded.push(0);
            while !padded.len().is_multiple_of(8) {
                padded.push(0);
            }
        }
        let ev = libc::inotify_event {
            wd,
            mask,
            cookie: 0,
            len: padded.len() as u32,
        };
        let hdr_len = std::mem::size_of::<libc::inotify_event>();
        let mut out = vec![0u8; hdr_len];
        // SAFETY: copying plain C struct bytes into freshly allocated buffer of exact size.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&ev as *const libc::inotify_event).cast::<u8>(),
                out.as_mut_ptr(),
                hdr_len,
            );
        }
        out.extend_from_slice(&padded);
        out
    }

    fn test_parents() -> HashMap<i32, WatchedParent> {
        let mut entries = HashMap::new();
        entries.insert(
            OsString::from("settings.json"),
            PathBuf::from("/home/u/.claude/settings.json"),
        );
        let mut parents = HashMap::new();
        parents.insert(
            7,
            WatchedParent {
                dir: PathBuf::from("/home/u/.claude"),
                entries,
            },
        );
        parents
    }

    #[test]
    fn parse_events_ignores_siblings_and_fails_closed_on_detach_and_overflow() {
        let parents = test_parents();

        // Sibling rename in the same parent is ignored.
        let mut buf = encode_event(7, libc::IN_MOVED_TO, b"auth.json");
        buf.extend(encode_event(7, libc::IN_DELETE, b".auth.json.tmp"));
        assert!(parse_events(&buf, &parents).is_ok());

        // Matching file triggers Replaced on MOVED_TO, MOVED_FROM, and DELETE.
        for mask in [libc::IN_MOVED_TO, libc::IN_MOVED_FROM, libc::IN_DELETE] {
            let ev = encode_event(7, mask, b"settings.json");
            assert_eq!(
                parse_events(&ev, &parents),
                Err(Detach::Replaced {
                    path: PathBuf::from("/home/u/.claude/settings.json"),
                    mask,
                })
            );
        }

        // Queue overflow (wd = -1) fails closed immediately.
        let mut overflow = encode_event(7, libc::IN_MOVED_TO, b"unrelated");
        overflow.extend(encode_event(-1, libc::IN_Q_OVERFLOW, b""));
        assert_eq!(parse_events(&overflow, &parents), Err(Detach::Overflow));

        // Parent loss fails closed.
        for mask in [
            libc::IN_DELETE_SELF,
            libc::IN_MOVE_SELF,
            libc::IN_IGNORED,
            libc::IN_UNMOUNT,
        ] {
            let ev = encode_event(7, mask, b"");
            assert_eq!(
                parse_events(&ev, &parents),
                Err(Detach::ParentLost {
                    dir: Some(PathBuf::from("/home/u/.claude")),
                    mask,
                })
            );
        }

        // Truncated header or name fails closed.
        assert!(matches!(
            parse_events(&[0u8; 4], &parents),
            Err(Detach::WatchError(_))
        ));
        let mut truncated = encode_event(7, libc::IN_MOVED_TO, b"settings.json");
        truncated.pop();
        assert!(matches!(
            parse_events(&truncated, &parents),
            Err(Detach::WatchError(_))
        ));
    }

    #[test]
    fn real_inotify_catches_rename_delete_parent_move_and_ignores_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap().join("login");
        fs::create_dir(&dir).unwrap();
        let settings = dir.join("settings.json");
        fs::write(&settings, "{}").unwrap();
        let meta = fs::symlink_metadata(&settings).unwrap();
        let lock = WatchLock {
            path: settings.clone(),
            dev: meta.dev(),
            ino: meta.ino(),
        };

        let watch = LockWatch::arm(std::slice::from_ref(&lock))
            .unwrap()
            .unwrap();
        assert!(watch.verify_all().is_ok());

        // Sibling atomic rename does not trip the watch.
        fs::write(dir.join(".auth.tmp"), "tok1").unwrap();
        fs::rename(dir.join(".auth.tmp"), dir.join("auth.json")).unwrap();
        assert!(watch.drain_check().is_ok());
        assert!(watch.verify_all().is_ok());

        // Atomic rename over the watched lock trips both inotify and verify_all.
        fs::write(dir.join(".settings.tmp"), "{\"a\":1}").unwrap();
        fs::rename(dir.join(".settings.tmp"), &settings).unwrap();
        assert!(matches!(
            watch.drain_check(),
            Err(Detach::Replaced { ref path, mask }) if *path == settings && mask & libc::IN_MOVED_TO != 0
        ));
        assert!(matches!(
            watch.verify_all(),
            Err(Detach::Mismatch { ref path, .. }) if *path == settings
        ));

        // Replacing with a symlink is caught by verify_all too.
        fs::write(dir.join("target"), "{}").unwrap();
        fs::remove_file(&settings).unwrap();
        symlink(dir.join("target"), &settings).unwrap();
        assert!(matches!(
            watch.verify_all(),
            Err(Detach::Mismatch { ref path, ref why }) if *path == settings && why.contains("symlink")
        ));

        // Moving the parent directory trips ParentLost.
        let watch2 = LockWatch::arm(&[WatchLock {
            path: dir.join("target"),
            dev: fs::symlink_metadata(dir.join("target")).unwrap().dev(),
            ino: fs::symlink_metadata(dir.join("target")).unwrap().ino(),
        }])
        .unwrap()
        .unwrap();
        let moved = dir.with_file_name("login-moved");
        fs::rename(&dir, &moved).unwrap();
        assert!(matches!(
            watch2.drain_check(),
            Err(Detach::ParentLost { dir: Some(ref d), mask }) if *d == dir && mask & libc::IN_MOVE_SELF != 0
        ));
    }
}
