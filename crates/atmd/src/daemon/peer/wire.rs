//! The lines of one exchange over one TCP connection, under one deadline.
//!
//! The deadline is for the whole exchange, not for each read: every read and write is given only the time
//! that is left, so a side that sends a byte now and then gains nothing. A line's limit is enforced while it
//! is read: no more than the limit and one byte is ever held for it.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// The most bytes one read takes.
const CHUNK: usize = 4096;

/// Why an exchange ended early.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum Stop {
    #[error("the other side closed the connection")]
    Closed,
    #[error("the exchange's deadline passed")]
    Deadline,
    #[error("a line was longer than its limit")]
    TooLong,
    #[error("the connection failed ({0})")]
    Io(io::ErrorKind),
}

/// What a limit too long for the clock is cut to.
const FAR: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) struct Wire {
    stream: TcpStream,
    deadline: Instant,
    /// What was read and not yet given out: the start of the next line.
    held: Vec<u8>,
}

impl Wire {
    /// The exchange on `stream` must end within `limit` from now.
    pub(super) fn new(stream: TcpStream, limit: Duration) -> Self {
        Self::until(stream, after(limit))
    }

    /// The exchange on `stream` must end by `deadline`, which may have started before the connection.
    pub(super) fn until(stream: TcpStream, deadline: Instant) -> Self {
        Self {
            stream,
            deadline,
            held: Vec::new(),
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    fn left(&self) -> Result<Duration, Stop> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(Stop::Deadline)
        } else {
            Ok(left)
        }
    }

    /// The next line, without its newline: at most `limit` bytes.
    pub(super) fn read_line(&mut self, limit: usize) -> Result<Vec<u8>, Stop> {
        loop {
            if let Some(end) = self.held.iter().position(|&byte| byte == b'\n') {
                if end > limit {
                    return Err(Stop::TooLong);
                }
                let rest = self.held.split_off(end + 1);
                let mut line = std::mem::replace(&mut self.held, rest);
                line.pop();
                return Ok(line);
            }
            if self.held.len() > limit {
                return Err(Stop::TooLong);
            }
            // One byte past the limit is enough to know the line is too long.
            let room = (limit + 1 - self.held.len()).min(CHUNK);
            let mut chunk = [0; CHUNK];
            let Some(buffer) = chunk.get_mut(..room) else {
                return Err(Stop::TooLong);
            };
            self.stream
                .set_read_timeout(Some(self.left()?))
                .map_err(stop)?;
            match self.stream.read(buffer) {
                Ok(0) => return Err(Stop::Closed),
                Ok(count) => self.held.extend(buffer.iter().take(count)),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) => return Err(stop(error)),
            }
        }
    }

    /// Writes `line` and its newline.
    pub(super) fn write_line(&mut self, line: &[u8]) -> Result<(), Stop> {
        let mut out = Vec::with_capacity(line.len() + 1);
        out.extend_from_slice(line);
        out.push(b'\n');
        let mut rest = out.as_slice();
        while !rest.is_empty() {
            self.stream
                .set_write_timeout(Some(self.left()?))
                .map_err(stop)?;
            match self.stream.write(rest) {
                Ok(0) => return Err(Stop::Closed),
                Ok(count) => rest = rest.get(count..).unwrap_or_default(),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) => return Err(stop(error)),
            }
        }
        Ok(())
    }
}

/// The moment `limit` from now. A limit the clock cannot hold (it is a setting, and can be any number) is
/// cut to a day, which no exchange lasts: adding it must not be what stops the daemon.
pub(super) fn after(limit: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(limit)
        .or_else(|| now.checked_add(FAR))
        .unwrap_or(now)
}

fn stop(error: io::Error) -> Stop {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Stop::Deadline,
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::UnexpectedEof => Stop::Closed,
        kind => Stop::Io(kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Shutdown, TcpListener};

    const LONG: Duration = Duration::from_secs(60);

    /// Two ends of one loopback connection.
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (far, _) = listener.accept().unwrap();
        (near, far)
    }

    #[test]
    fn lines_come_one_at_a_time_without_their_newline() {
        let (near, mut far) = pair();
        far.write_all(b"one\ntwo\n\nthr").unwrap();
        far.write_all(b"ee\n").unwrap();
        let mut wire = Wire::new(near, LONG);
        for line in ["one", "two", "", "three"] {
            assert_eq!(wire.read_line(16).unwrap(), line.as_bytes());
        }
        far.shutdown(Shutdown::Both).unwrap();
        assert_eq!(wire.read_line(16), Err(Stop::Closed));
    }

    #[test]
    fn a_written_line_ends_with_one_newline() {
        let (near, far) = pair();
        let mut wire = Wire::new(near, LONG);
        wire.write_line(b"hello").unwrap();
        wire.write_line(&vec![b'x'; 100_000]).unwrap();
        drop(wire);
        let mut all = Vec::new();
        (&far).read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), 6 + 100_001);
        assert!(all.starts_with(b"hello\nxxx") && all.ends_with(b"x\n"));
    }

    #[test]
    fn a_line_may_be_as_long_as_its_limit_and_no_longer() {
        let (near, mut far) = pair();
        let mut wire = Wire::new(near, LONG);
        far.write_all(&[&[b'a'; 8][..], b"\n"].concat()).unwrap();
        assert_eq!(wire.read_line(8).unwrap(), [b'a'; 8]);
        far.write_all(&[&[b'a'; 9][..], b"\n"].concat()).unwrap();
        assert_eq!(wire.read_line(8), Err(Stop::TooLong));
    }

    #[test]
    fn the_limit_is_enforced_while_reading_before_any_newline_comes() {
        let (near, mut far) = pair();
        let mut wire = Wire::new(near, LONG);
        // No newline, and the sender stays connected: the reader stops at the limit, not at the deadline.
        far.write_all(&vec![b'a'; 4 * 1024 + 1]).unwrap();
        assert_eq!(wire.read_line(4 * 1024), Err(Stop::TooLong));
        assert!(wire.held.len() <= 4 * 1024 + 1);
    }

    #[test]
    fn a_first_line_within_its_limit_leaves_a_long_second_line_whole() {
        let (near, mut far) = pair();
        let mut wire = Wire::new(near, LONG);
        let second = vec![b'b'; 20_000];
        far.write_all(&[b"first\n", second.as_slice(), b"\n"].concat())
            .unwrap();
        assert_eq!(wire.read_line(8).unwrap(), b"first");
        assert_eq!(wire.read_line(1024 * 1024).unwrap(), second);
    }

    #[test]
    fn the_deadline_is_for_the_whole_exchange() {
        let (near, mut far) = pair();
        // Nothing here has to happen inside a short time: the first line is read under a long limit.
        let mut wire = Wire::new(near, LONG);
        far.write_all(b"one\n").unwrap();
        assert_eq!(wire.read_line(16).unwrap(), b"one");
        // The deadline is moved to a moment from now, and nothing more comes: the read that waits ends at
        // it, not a whole limit after the line before.
        let deadline = Instant::now() + Duration::from_millis(100);
        wire.deadline = deadline;
        assert_eq!(wire.read_line(16), Err(Stop::Deadline));
        assert!(Instant::now() >= deadline);
        // And nothing is read or written after it, though a line is there and there is room to write.
        far.write_all(b"two\n").unwrap();
        assert_eq!(wire.read_line(16), Err(Stop::Deadline));
        assert_eq!(wire.write_line(b"late"), Err(Stop::Deadline));
    }

    #[test]
    fn an_exchange_whose_deadline_has_passed_reads_and_writes_nothing() {
        let (near, mut far) = pair();
        far.write_all(b"one\n").unwrap();
        let mut wire = Wire::until(near, Instant::now());
        assert_eq!(wire.read_line(16), Err(Stop::Deadline));
        assert_eq!(wire.write_line(b"late"), Err(Stop::Deadline));
    }

    #[test]
    fn a_limit_the_clock_cannot_hold_is_a_long_one_and_not_a_panic() {
        for limit in [Duration::MAX, Duration::from_secs(u64::MAX)] {
            let before = Instant::now();
            assert!(after(limit) >= before + Duration::from_secs(60 * 60));
        }
        let before = Instant::now();
        assert!(after(Duration::from_secs(10)) >= before + Duration::from_secs(10));
    }
}
