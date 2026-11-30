//! Sender-side snapshots in the optional chat share, not the upload store.
use anyhow::{ensure, Context, Result};
use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};

const CAP: u64 = 32 * 1024 * 1024;
type Updates = mpsc::Sender<(usize, String)>;

pub(super) async fn rewrite(paths: &mut [String]) {
    if let Err(e) = rewrite_with(paths, Duration::from_secs(5), copy_files).await {
        warn(e);
    }
}

async fn rewrite_with(
    paths: &mut [String],
    budget: Duration,
    work: impl FnOnce(Vec<String>, Updates) + Send + 'static,
) -> Result<()> {
    if !(1..=32).contains(&paths.len()) {
        return Ok(());
    }
    let (tx, mut rx) = mpsc::channel(1);
    let sources = paths.to_vec();
    std::thread::Builder::new().spawn(move || work(sources, tx))?;
    timeout(budget, async {
        while let Some((slot, path)) = rx.recv().await {
            if let Some(old) = paths.get_mut(slot) {
                *old = path;
            }
        }
    })
    .await
    .context("copy timed out")
}

fn warn(reason: impl std::fmt::Display) {
    let _ = writeln!(io::stderr().lock(), "warning: attachment copy: {reason}");
}

fn copy_files(paths: Vec<String>, tx: Updates) {
    let Some(root) = dirs::data_dir().map(|dir| dir.join("atm-chat/shared")) else {
        return;
    };
    match root.canonicalize() {
        Ok(canonical) if canonical.as_os_str() == root.as_os_str() && root.is_dir() => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        _ => return warn("shared directory must be canonical"),
    }
    for (slot, path) in paths.iter().map(Path::new).enumerate() {
        let shared = path.starts_with(&root) && !path.iter().any(|part| part == "..");
        if tx.is_closed() || shared {
            continue;
        }
        match snapshot(&root, path, &tx) {
            Ok(path) => drop(tx.blocking_send((slot, path))),
            Err(e) if !tx.is_closed() => warn(format_args!("{path:?}: {e}")),
            Err(_) => break,
        }
    }
}

// The pinned file's length, ctime seconds, and ctime nanoseconds.
type FileVersion = (u64, i64, i64);

fn unchanged(before: FileVersion, after: FileVersion, copied: u64) -> bool {
    copied == before.0 && before == after
}

fn leaf(name: Option<&OsStr>) -> String {
    let name = name.and_then(OsStr::to_str).unwrap_or("file");
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let leaf = name.trim_start_matches('.').replace(|c| !safe(c), "_");
    if leaf.is_empty() {
        "file".to_owned()
    } else {
        leaf
    }
}

fn snapshot(root: &Path, path: &Path, tx: &Updates) -> Result<String> {
    // O_PATH pins without opening a device or FIFO for I/O. Reopen exactly that
    // object only once it is known to be a regular file, never a final symlink.
    let pinned = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = pinned.metadata()?;
    ensure!(
        before.is_file() && before.len() <= CAP,
        "not a regular file of at most 32 MiB"
    );
    let mut source = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))?.take(CAP);
    let mut nonce = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let random = u64::from_ne_bytes(nonce);
    let now = chrono::Utc::now().timestamp_millis();
    let dir = root.join(format!("{now}-{random:016x}"));
    let dest = dir.join(leaf(path.file_name()));
    let sent = dest.to_str().context("copy path must be UTF-8")?;
    ensure!(sent.len() <= 4096, "copy path exceeds 4096 bytes");
    ensure!(!tx.is_closed(), "copy cancelled");
    DirBuilder::new().mode(0o700).create(&dir)?;
    let partial = dir.join(".partial");
    let result = (|| {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)?;
        let len = io::copy(&mut source, &mut out)?;
        let version = |m: &fs::Metadata| (m.len(), m.ctime(), m.ctime_nsec());
        ensure!(
            unchanged(version(&before), version(&pinned.metadata()?), len),
            "source changed during copy"
        );
        ensure!(!tx.is_closed(), "copy cancelled");
        fs::rename(&partial, &dest)?;
        Ok(sent.to_owned())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
        let _ = fs::remove_dir(&dir);
    }
    result
}

#[cfg(test)]
#[path = "post_files_tests.rs"]
mod tests;
