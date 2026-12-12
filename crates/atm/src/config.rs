//! Reading the CLI's shared config.toml.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// More than a settings file holds: a longer one is not read in full.
pub(crate) const CONFIG_MAX: u64 = 1 << 20;

pub(crate) fn read(path: &Path) -> io::Result<String> {
    let not_regular = || io::Error::other("it must be a regular file");
    // Follow links as before, but don't wait for a writer if the target is a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            // Some non-files (like sockets) can't be opened. Use path metadata only to diagnose that error.
            if e.kind() != io::ErrorKind::NotFound && path.metadata().is_ok_and(|m| !m.is_file()) {
                not_regular()
            } else {
                e
            }
        })?;
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.take(CONFIG_MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CONFIG_MAX {
        return Err(io::Error::other("it is longer than 1 MiB"));
    }
    String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })
}

#[cfg(test)]
pub(crate) fn with_config_fifo<T: Send + 'static>(
    load: impl FnOnce(&atm_core::paths::Paths) -> T + Send + 'static,
) -> T {
    use atm_core::paths::Paths;
    use std::{process::Command, sync::mpsc, thread, time::Duration};

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    // No writer: a blocking open would never return. Let the test fail even in that case.
    assert!(Command::new("mkfifo")
        .arg(paths.config())
        .status()
        .unwrap()
        .success());
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || tx.send(load(&paths)).unwrap());
    let result = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("loading a config.toml FIFO must return without a writer");
    worker.join().unwrap();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_config_is_rejected_before_utf8_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut text = "a".repeat(CONFIG_MAX as usize);
        text.push('é');
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            read(&path).unwrap_err().to_string(),
            "it is longer than 1 MiB"
        );
    }
}
