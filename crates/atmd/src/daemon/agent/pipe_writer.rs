//! FIFO framing and crash recovery for one agent.
use crate::{launcher, track::Tracker};
use atm_core::harness::{AckMode, Dialect, Event, WritePolicy};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// The queue alone appears in delivery.json. The FIFO is opened for this run after restore.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct PipeWriter {
    pub(super) pending: VecDeque<Pending>,
    #[serde(skip)]
    pub(super) fd: Option<File>,
    #[serde(skip)]
    pub(super) capacity: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) marker: String,
    pub(super) line: String,
    pub(super) written: usize,
    pub(super) uncertain: bool,
    /// A line of atmd's own (an interrupt, a question) rather than a message. Its answer is not a receipt, so a
    /// restart cannot tell from the output whether it went out: it is marked uncertain while it is written, and an
    /// uncertain one is dropped, never sent twice.
    #[serde(default)]
    pub(super) control: bool,
}

impl Pending {
    pub(super) fn new(marker: String, line: String) -> Self {
        Self {
            marker,
            line,
            written: 0,
            uncertain: false,
            control: false,
        }
    }

    pub(super) fn control(marker: String, line: String) -> Self {
        Self {
            control: true,
            ..Self::new(marker, line)
        }
    }
}

pub(super) enum WriteResult {
    Blocked,
    Progress,
    Sent(String),
}

pub(super) struct Attempt {
    pub(super) checkpoint: bool,
}

impl PipeWriter {
    pub(super) fn open(&mut self, path: &Path) -> io::Result<()> {
        self.fd = match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => Some(file),
            Err(error)
                if error.raw_os_error() == Some(libc::ENXIO)
                    || error.kind() == io::ErrorKind::NotFound =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(pipe) = &self.fd {
            // A line that fits is written whole or not at all, so the bigger the better.
            if let Some(max) = fs::read_to_string("/proc/sys/fs/pipe-max-size")
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                let _ = launcher::set_pipe_size(pipe, max);
            }
            self.capacity = launcher::pipe_size(pipe)?;
        }
        Ok(())
    }

    pub(super) fn too_long(&self, len: usize) -> bool {
        self.fd.is_some() && len > self.capacity
    }

    pub(super) fn contains(&self, marker: &str) -> bool {
        self.pending.iter().any(|p| p.marker == marker)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(super) fn enqueue(&mut self, dialect: &mut dyn Dialect, marker: String, line: String) {
        if let AckMode::Queue(queue) = dialect.ack_mode() {
            queue.enqueued(&marker);
        }
        self.pending.push_back(Pending::new(marker, line));
    }

    pub(super) fn question(&mut self, marker: String, line: String) {
        self.pending.push_back(Pending::control(marker, line));
    }

    pub(super) fn interrupt(&mut self, marker: String, line: String) {
        // Never split a frame that already has bytes in the pipe.
        let in_progress = self
            .pending
            .front()
            .is_some_and(|p| p.written > 0 || p.uncertain);
        self.pending
            .insert(usize::from(in_progress), Pending::control(marker, line));
    }

    /// The front line's marker, when it is a message none of which is in the pipe. Not a replay after a partial
    /// write (`repair` began it with a newline; no dialect's line begins with one): part of it went out, and its
    /// newline must still end that fragment.
    pub(super) fn unsent_front(&self) -> Option<&str> {
        self.pending
            .front()
            .filter(|p| p.written == 0 && !p.uncertain && !p.control && !p.line.starts_with('\n'))
            .map(|p| p.marker.as_str())
    }

    pub(super) fn acknowledged(&mut self, marker: &str) {
        self.pending.retain(|p| p.marker != marker);
    }

    /// None of the message could have reached the harness. A replay frame beginning with a
    /// newline still has to end the partial write already in the pipe.
    pub(super) fn is_unsent(&self, marker: &str) -> bool {
        self.pending.iter().any(|p| {
            p.marker == marker
                && !p.control
                && p.written == 0
                && !p.uncertain
                && !p.line.starts_with('\n')
        })
    }

    /// Rewind an unsent message and the unwritten messages after it, so already-formatted later
    /// frames can't jump its replacement. Controls keep their priority.
    pub(super) fn rewind_from(&mut self, dialect: &mut dyn Dialect, marker: &str) -> Vec<String> {
        let mut rewind = false;
        self.withdraw_unsent(dialect, |p| {
            rewind |= p.marker == marker;
            rewind && !p.control && !p.line.starts_with('\n')
        })
    }

    /// Withdraw only frames proven to have no bytes in the pipe. Controls have no dialect queue entry.
    pub(super) fn withdraw_unsent(
        &mut self,
        dialect: &mut dyn Dialect,
        mut matches: impl FnMut(&Pending) -> bool,
    ) -> Vec<String> {
        let mut dropped = Vec::new();
        self.pending.retain(|p| {
            if p.uncertain || p.written > 0 || !matches(p) {
                return true;
            }
            if !p.control {
                if let AckMode::Queue(queue) = dialect.ack_mode() {
                    queue.dropped(&p.marker);
                }
            }
            dropped.push(p.marker.clone());
            false
        });
        dropped
    }

    pub(super) fn repair(
        &mut self,
        id: &str,
        policy: WritePolicy,
        tracker: &mut Tracker,
    ) -> Option<Event> {
        // An interrupt sent twice could end the turn after the one it was for. One that may not have gone out
        // is lost: the next interrupt writes another.
        let mut lost = Vec::new();
        self.pending.retain(|p| {
            let sent = p.control && (p.uncertain || p.written > 0);
            if sent {
                eprintln!("{id}: not sending {} again after a restart", p.marker);
                lost.push(p.marker.clone());
            }
            !sent
        });
        for marker in lost {
            tracker.lost(&marker);
        }
        let capacity = self.capacity;
        if let Some(front) = self.pending.front_mut().filter(|p| p.uncertain) {
            if policy == WritePolicy::HoldUncertain {
                // Captured: agy 1.5.22, 2026-12-02. A byte-identical replay started a
                // second, unmarked turn; there was no separate settled output. Hold
                // this line and all later writes until Taken proves it arrived. If
                // atmd died just before the write, delivery stalls until agent stop.
                let marker = front.marker.clone();
                eprintln!("{}: holding delivery after uncertain write {marker}", id);
                return Some(Event::Received { marker });
            }
            front.uncertain = false;
            if front.written == 0 && fits(front.line.len(), capacity) {
                // Written whole or not at all: replay it as it is (rule 13's rare duplicate).
                eprintln!(
                    "{}: replaying {} after an uncertain whole write",
                    id, front.marker
                );
                return None;
            }
            eprintln!(
                "{}: replaying {} after an uncertain partial write",
                id, front.marker
            );
            // Captured: claude 2.1.334 and pi 1.6.1, 2026-12-02, real runs (Task 17): the first 4096 bytes of
            // a longer line, a newline, then the whole line. claude printed "Error parsing streaming input
            // line (type=user, 4096 chars): SyntaxError" and exited with code 1 before the replay. pi answered
            // {"type":"response","command":"parse","success":false,"error":"Failed to parse command: ..."}
            // with no id, carried on, and took the replayed line as usual. Only a line too long for the
            // pipe, or one whose write came back short, gets here. No ordinary message is that long: within
            // MAX_BODY it takes a body that is mostly control characters (six bytes each as JSON), or nearly
            // all line ends (four each, with the "> " mark), to pass a 1 MiB pipe. End that fragment before
            // replaying the full line; never append a new JSON object to stale bytes.
            if !front.line.starts_with('\n') {
                front.line.insert(0, '\n');
            }
            front.written = 0;
        }
        None
    }

    /// Marks writes that need a durable uncertain checkpoint before the FIFO may receive bytes.
    pub(super) fn prepare_write(&mut self, policy: WritePolicy) -> io::Result<Option<Attempt>> {
        let (Some(pipe), Some(front)) = (&self.fd, self.pending.front_mut()) else {
            return Ok(None);
        };
        let replay = policy == WritePolicy::Replay;
        if !replay && front.uncertain {
            return Ok(None);
        }
        if front.written == 0 && (!replay || fits(front.line.len(), self.capacity)) {
            let unread = launcher::pipe_unread(pipe)?;
            if !(fits(front.line.len(), self.capacity.saturating_sub(unread))
                || !replay && unread == 0)
            {
                return Ok(None);
            }
        }
        let checkpoint = !replay || front.control || front.line.len() > libc::PIPE_BUF;
        front.uncertain = checkpoint;
        Ok(Some(Attempt { checkpoint }))
    }

    /// Writes at most once.
    pub(super) fn write(&mut self) -> io::Result<WriteResult> {
        let (Some(pipe), Some(front)) = (self.fd.as_mut(), self.pending.front_mut()) else {
            return Ok(WriteResult::Blocked);
        };
        let bytes = front
            .line
            .as_bytes()
            .get(front.written..)
            .ok_or_else(|| io::Error::other("invalid pending cursor"))?;
        let result = pipe.write(bytes);
        front.uncertain = false;
        match result {
            Ok(n) if n == bytes.len() => {
                let marker = front.marker.clone();
                self.pending.pop_front();
                Ok(WriteResult::Sent(marker))
            }
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                front.written += n;
                Ok(WriteResult::Progress)
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(WriteResult::Blocked),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(WriteResult::Progress),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                self.fd = None;
                Ok(WriteResult::Blocked)
            }
            Err(error) => Err(error),
        }
    }
}
/// A line of `len` bytes goes whole into a pipe with `room` bytes free. The margin is because a pipe
/// keeps data in page-sized slots, and the unread bytes may leave the first and last ones part empty.
fn fits(len: usize, room: usize) -> bool {
    len.saturating_add(2 * launcher::page_size()) <= room
}
