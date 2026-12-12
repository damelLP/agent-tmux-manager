//! Connect, send one request, read its reply lines.

use atm_core::limits::MAX_LINE;
use atm_protocol::{Body, Request, Response, WireError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("atmd is not running (no daemon at {})", .0.display())]
    NotRunning(PathBuf),
    #[error("{}", .0.message)]
    Daemon(WireError),
    #[error("atmd did not answer in time")]
    Timeout,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Opens one connection to `socket`, sends one request and returns its result.
/// Each socket read or write waits at most `wait`: it is no limit on the whole request.
pub fn call(
    socket: &Path,
    method: &str,
    params: serde_json::Value,
    wait: Duration,
) -> Result<serde_json::Value, CallError> {
    open(socket, method, params, wait)?
        .next(Some(wait))?
        .ok_or_else(|| incomplete_reply().into())
}

/// One connection whose request may have more than one reply line.
pub struct Lines {
    reader: BufReader<UnixStream>,
    partial: Vec<u8>,
}

impl Lines {
    /// The next reply line. `None` for `wait`: no limit. `Ok(None)`: atmd closed the connection.
    pub fn next(&mut self, wait: Option<Duration>) -> Result<Option<serde_json::Value>, CallError> {
        self.reader.get_ref().set_read_timeout(wait)?;
        // A timed read may have consumed the start of this line. Keep it for the next read.
        let remaining = MAX_LINE - self.partial.len();
        (&mut self.reader)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.partial)
            .map_err(timeout)?;
        if self.partial.is_empty() {
            return Ok(None);
        }
        if !self.partial.ends_with(b"\n") {
            self.partial.clear();
            return Err(incomplete_reply().into());
        }
        let response = serde_json::from_slice::<Response>(&self.partial)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        self.partial.clear();
        match response?.body {
            Body::Result(value) => Ok(Some(value)),
            Body::Error(e) => Err(CallError::Daemon(e)),
        }
    }
}

/// Opens one connection to `socket` and sends one request; read its reply lines with `Lines::next`.
/// `wait` bounds each write.
pub fn open(
    socket: &Path,
    method: &str,
    params: serde_json::Value,
    wait: Duration,
) -> Result<Lines, CallError> {
    let mut stream = UnixStream::connect(socket).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            CallError::NotRunning(socket.to_path_buf())
        }
        _ => CallError::Io(e),
    })?;
    stream.set_write_timeout(Some(wait))?;

    let request = Request {
        id: "1".into(),
        method: method.into(),
        params,
    };
    let mut line = serde_json::to_vec(&request).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).map_err(timeout)?;

    Ok(Lines {
        reader: BufReader::new(stream),
        partial: Vec::new(),
    })
}

fn incomplete_reply() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "atmd closed the connection without a full reply",
    )
}

fn timeout(e: io::Error) -> CallError {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => CallError::Timeout,
        _ => CallError::Io(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    /// Answers one connection with `reply` and returns the request line it read.
    fn serve_once(socket: &Path, reply: &'static str) -> JoinHandle<String> {
        let listener = UnixListener::bind(socket).unwrap();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            conn.write_all(reply.as_bytes()).unwrap();
            line
        })
    }

    #[test]
    fn lines_reads_until_close() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("lines.sock");
        let wait = Duration::from_secs(2);
        let server = serve_once(
            &socket,
            "{\"id\":\"1\",\"result\":1}\n{\"id\":\"1\",\"result\":2}\n",
        );
        let mut lines = open(&socket, "history", json!({}), wait).unwrap();
        assert_eq!(lines.next(Some(wait)).unwrap(), Some(json!(1)));
        assert_eq!(lines.next(Some(wait)).unwrap(), Some(json!(2)));
        assert_eq!(lines.next(Some(wait)).unwrap(), None);
        server.join().unwrap();
    }

    #[test]
    fn an_error_line_is_a_daemon_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("error.sock");
        let wait = Duration::from_secs(2);
        let server = serve_once(
            &socket,
            "{\"id\":\"1\",\"result\":1}\n{\"id\":\"1\",\"error\":{\"code\":\"refused\",\"message\":\"no\"}}\n",
        );
        let mut lines = open(&socket, "send", json!({}), wait).unwrap();
        assert_eq!(lines.next(Some(wait)).unwrap(), Some(json!(1)));
        match lines.next(Some(wait)) {
            Err(CallError::Daemon(e)) => {
                assert_eq!((e.code.as_str(), e.message.as_str()), ("refused", "no"));
            }
            other => panic!("expected a daemon error, got {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn next_with_a_limit_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("timeout.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (release, hold) = mpsc::channel();
        let server = thread::spawn(move || {
            let (_conn, _) = listener.accept().unwrap();
            let _ = hold.recv_timeout(Duration::from_secs(2));
        });
        let mut lines = open(&socket, "history", json!({}), Duration::from_secs(2)).unwrap();
        assert!(matches!(
            lines.next(Some(Duration::from_millis(30))),
            Err(CallError::Timeout)
        ));
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn next_without_a_limit_waits() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("wait.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (prefix_written, prefix_ready) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&conn).read_line(&mut request).unwrap();
            conn.write_all(b"{\"id\":\"1\",\"result\":").unwrap();
            prefix_written.send(()).unwrap();
            hold.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(300));
            conn.write_all(b"\"answer\"}\n").unwrap();
        });
        let wait = Duration::from_millis(30);
        let mut lines = open(&socket, "send", json!({}), wait).unwrap();
        prefix_ready.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(lines.next(Some(wait)), Err(CallError::Timeout)));
        release.send(()).unwrap();
        assert_eq!(lines.next(None).unwrap(), Some(json!("answer")));
        server.join().unwrap();
    }

    #[test]
    fn replies() {
        let dir = tempfile::tempdir().unwrap();
        let wait = Duration::from_secs(5);

        let socket = dir.path().join("ok.sock");
        let server = serve_once(
            &socket,
            "{\"id\":\"1\",\"result\":{\"id\":\"r\",\"pid\":7}}\n",
        );
        let value = call(&socket, "start", json!({"dir": "/x"}), wait).unwrap();
        assert_eq!(value, json!({"id": "r", "pid": 7}));
        let sent: serde_json::Value = serde_json::from_str(&server.join().unwrap()).unwrap();
        assert_eq!(
            sent,
            json!({"id": "1", "method": "start", "params": {"dir": "/x"}})
        );

        let socket = dir.path().join("err.sock");
        let server = serve_once(
            &socket,
            "{\"id\":\"1\",\"error\":{\"code\":\"not_found\",\"message\":\"m\"}}\n",
        );
        match call(&socket, "stop", json!({"id": "r"}), wait) {
            Err(CallError::Daemon(e)) => {
                assert_eq!((e.code.as_str(), e.message.as_str()), ("not_found", "m"))
            }
            other => panic!("expected a daemon error, got {other:?}"),
        }
        server.join().unwrap();

        let missing = dir.path().join("none.sock");
        match call(&missing, "stop", json!({"id": "r"}), wait) {
            Err(CallError::NotRunning(p)) => assert_eq!(p, missing),
            other => panic!("expected NotRunning, got {other:?}"),
        }
    }
}
