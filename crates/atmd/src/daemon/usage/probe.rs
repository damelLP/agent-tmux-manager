//! A short-lived harness exchange with one deadline and bounded output. Never surface raw harness output.

use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Take, Write},
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(super) const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: u64 = 1024 * 1024;

pub(super) struct Probe {
    child: Child,
    output: BufReader<Take<Deadline>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StartError {
    #[error("cannot open probe stream: {0}")]
    Stream(io::Error),
    #[error("cannot start usage probe: {0}")]
    Spawn(io::Error),
}

impl Probe {
    #[cfg(any(test, feature = "codex", feature = "agy"))]
    pub(super) fn start(command: Command, timeout: Duration) -> Result<Self, StartError> {
        Self::before(command, Instant::now() + timeout)
    }

    pub(super) fn before(mut command: Command, deadline: Instant) -> Result<Self, StartError> {
        let (reader, writer) = UnixStream::pair().map_err(StartError::Stream)?;
        let child = command
            .stdin(Stdio::piped())
            .stdout(OwnedFd::from(writer))
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(StartError::Spawn)?;
        Ok(Self {
            child,
            output: BufReader::new(Deadline(reader, deadline).take(MAX_OUTPUT)),
        })
    }

    /// Requests here are a handful of fixed small lines, which fit in the empty stdin pipe.
    pub(super) fn send(&mut self, request: &Value) -> Result<(), String> {
        let mut line = serde_json::to_vec(request).map_err(|_| "invalid probe request")?;
        line.push(b'\n');
        self.child
            .stdin
            .as_mut()
            .ok_or("probe input is closed")?
            .write_all(&line)
            .map_err(|_| "harness closed probe input".into())
    }

    pub(super) fn close_input(&mut self) {
        self.child.stdin.take();
    }

    #[cfg(any(test, feature = "agy"))]
    pub(super) fn read_text(&mut self) -> Result<String, String> {
        let mut bytes = Vec::new();
        self.output.read_to_end(&mut bytes).map_err(read_error)?;
        if self.output.get_ref().limit() == 0 {
            return Err("usage probe output exceeded limit".into());
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(super) fn wait_for(&mut self, matches: impl Fn(&Value) -> bool) -> Result<Value, String> {
        let mut line = Vec::new();
        loop {
            let count = self
                .output
                .read_until(b'\n', &mut line)
                .map_err(read_error)?;
            if count == 0 || !line.ends_with(b"\n") {
                return Err(if self.output.get_ref().limit() == 0 {
                    "usage probe output exceeded limit"
                } else {
                    "harness exited without a usage response"
                }
                .into());
            }
            if let Ok(value) = serde_json::from_slice(&line) {
                if matches(&value) {
                    return Ok(value);
                }
            }
            line.clear();
        }
    }
}

fn read_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "usage probe timed out",
        _ => "cannot read usage response",
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        // The child was made leader of its own process group; its PID cannot be reused before we reap it.
        // SAFETY: a negative PID signals only that process group.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

struct Deadline(UnixStream, Instant);

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let time = self.1.saturating_duration_since(Instant::now());
        if time.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(time))?;
        self.0.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_also_bounds_a_partial_line_held_open_by_a_descendant() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf '{'; sleep 30 &"]);
        let start = Instant::now();
        let mut probe = Probe::start(command, Duration::from_millis(150)).unwrap();
        assert_eq!(
            probe.wait_for(|_| true).unwrap_err(),
            "usage probe timed out"
        );
        drop(probe);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn deadline_bounds_reading_a_text_table_until_eof() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'Quota:\\n'; sleep 30 &"]);
        let start = Instant::now();
        let mut probe = Probe::start(command, Duration::from_millis(150)).unwrap();
        probe.close_input();
        assert_eq!(probe.read_text().unwrap_err(), "usage probe timed out");
        drop(probe);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
