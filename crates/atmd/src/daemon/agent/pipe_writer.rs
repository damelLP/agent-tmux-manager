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

// Two capped 32 KiB brief sections and a 16 KiB fallback soul leave room for the greeting,
// JSON framing, and an ordinary first message without reserving pipe-max-size for every seat.
pub(super) const DEFAULT_CAPACITY: usize = 128 * 1024;

/// The queue alone appears in delivery.json. The FIFO is opened for this run after restore.
#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct PipeWriter {
    pub(super) pending: VecDeque<Pending>,
    #[serde(skip)]
    pub(super) fd: Option<File>,
    #[serde(skip)]
    pub(super) capacity: usize,
    #[cfg(test)]
    #[serde(skip)]
    pub(super) size: Option<fn(&File) -> io::Result<usize>>,
    #[cfg(test)]
    #[serde(skip)]
    pub(super) resize: Option<fn(&File, usize) -> io::Result<()>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) marker: String,
    pub(super) line: String,
    pub(super) written: usize,
    pub(super) uncertain: bool,
    /// Evidence saved before an uncertain attempt. A reopened FIFO may get a different capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    write_window: Option<WriteWindow>,
    /// A line of atmd's own (an interrupt, a question) rather than a message. Its answer is not a receipt, so a
    /// restart cannot tell from the output whether it went out: it is marked uncertain while it is written, and an
    /// uncertain one is dropped, never sent twice.
    #[serde(default)]
    pub(super) control: bool,
}

#[derive(Serialize, Deserialize)]
struct WriteWindow {
    capacity: usize,
    observed_empty: bool,
}

impl Pending {
    pub(super) fn new(marker: String, line: String) -> Self {
        Self {
            marker,
            line,
            written: 0,
            uncertain: false,
            write_window: None,
            control: false,
        }
    }

    pub(super) fn control(marker: String, line: String) -> Self {
        Self {
            control: true,
            ..Self::new(marker, line)
        }
    }

    fn unsent_message(&self) -> bool {
        self.written == 0 && !self.uncertain && !self.control && !self.line.starts_with('\n')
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
        self.capacity = 0;
        if let Some(pipe) = &self.fd {
            let target = pipe_max_size()
                .unwrap_or(DEFAULT_CAPACITY)
                .min(DEFAULT_CAPACITY);
            let current = self.get_size(pipe)?;
            // Shrink a FIFO left by the last daemon if the occupied pages fit. If the kernel
            // denies a resize (e.g. EBUSY on shrink or EPERM on growth), use the actual capacity.
            self.capacity = if current != target && self.set_size(pipe, target).is_ok() {
                self.get_size(pipe)?
            } else {
                current
            };
        }
        Ok(())
    }

    fn get_size(&self, pipe: &File) -> io::Result<usize> {
        #[cfg(test)]
        if let Some(size) = self.size {
            return size(pipe);
        }
        launcher::pipe_size(pipe)
    }

    fn set_size(&self, pipe: &File, size: usize) -> io::Result<()> {
        #[cfg(test)]
        if let Some(resize) = self.resize {
            return resize(pipe, size);
        }
        launcher::set_pipe_size(pipe, size)
    }

    /// Ensure a whole frame fits in an empty FIFO. No open FIFO is not a resize refusal.
    pub(super) fn fit_line(&mut self, len: usize) -> Result<(), String> {
        let Some(pipe) = self.fd.as_ref().filter(|_| len > self.capacity) else {
            return Ok(());
        };
        let max =
            pipe_max_size().map_err(|error| format!("cannot read fs.pipe-max-size: {error}"))?;
        if len > max {
            return Err(format!(
                "line is {len} bytes, over fs.pipe-max-size ({max} bytes); shorten the message"
            ));
        }
        let page = launcher::page_size();
        let target = len
            .div_ceil(page)
            .checked_next_power_of_two()
            .and_then(|pages| pages.checked_mul(page))
            .unwrap_or(max)
            .min(max);
        self.set_size(pipe, target).map_err(|error| match error.raw_os_error() {
            Some(libc::EPERM) => format!(
                "cannot grow the input pipe from {} to {target} bytes: the per-user pipe budget is full; run fewer seats or raise fs.pipe-user-pages-soft",
                self.capacity
            ),
            _ => format!("cannot grow the input pipe to {target} bytes: {error}"),
        })?;
        self.capacity = self.get_size(pipe).map_err(|error| {
            format!("cannot read input pipe capacity after growing it: {error}")
        })?;
        if len > self.capacity {
            return Err(format!(
                "input pipe only holds {} bytes after growth; the line needs {len}",
                self.capacity
            ));
        }
        Ok(())
    }

    /// Grow before the first byte. Replay dialects may still stream if the kernel won't grow
    /// the pipe; whole-frame dialects must refuse the message instead.
    pub(super) fn fit_front(&mut self, dialect: &mut dyn Dialect) -> Option<(String, String)> {
        let len = self
            .pending
            .front()
            .filter(|p| p.unsent_message())?
            .line
            .len();
        let why = self.fit_line(len).err()?;
        if dialect.write_policy() == WritePolicy::Replay {
            return None;
        }
        let marker = self.pending.pop_front()?.marker;
        if let AckMode::Queue(queue) = dialect.ack_mode() {
            queue.dropped(&marker);
        }
        Some((marker, why))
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
            .filter(|p| p.unsent_message())
            .map(|p| p.marker.as_str())
    }

    pub(super) fn acknowledged(&mut self, marker: &str) {
        self.pending.retain(|p| p.marker != marker);
    }

    /// None of the message could have reached the harness. A replay frame beginning with a
    /// newline still has to end the partial write already in the pipe.
    pub(super) fn is_unsent(&self, marker: &str) -> bool {
        self.pending
            .iter()
            .any(|p| p.marker == marker && p.unsent_message())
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
            let len = front.line.len();
            let known_whole = front
                .write_window
                .take()
                .is_some_and(|at| len <= libc::PIPE_BUF || at.observed_empty && len <= at.capacity);
            if front.written == 0 && known_whole {
                // No partial write from lack of room: replay it as it is (rule 13's rare duplicate).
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
            // with no id, carried on, and took the replayed line as usual. When the old checkpoint cannot
            // rule out a partial line, end the possible fragment before replaying the full line; never
            // append a new JSON object to stale bytes.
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
        let len = front.line.len();
        let mut observed_empty = false;
        if front.written == 0 {
            if !replay {
                // Long nonblocking writes are only guaranteed to fit in an empty pipe. For
                // shorter writes the kernel guarantees either all bytes or EAGAIN.
                if len > self.capacity || len > libc::PIPE_BUF && launcher::pipe_unread(pipe)? != 0
                {
                    return Ok(None);
                }
            } else if len <= self.capacity && (len > libc::PIPE_BUF || fits(len, self.capacity)) {
                let unread = launcher::pipe_unread(pipe)?;
                observed_empty = unread == 0;
                // Even a line that uses the whole capacity fits in an empty pipe. The
                // cushion is needed only against the room estimate for a part-full pipe.
                if !observed_empty && !fits(len, self.capacity.saturating_sub(unread)) {
                    return Ok(None);
                }
            }
        }
        let checkpoint = !replay || front.control || len > libc::PIPE_BUF;
        front.uncertain = checkpoint;
        // atmd is the only writer: after an empty observation, the reader cannot use up space.
        // For a part-full pipe, bytes unread do not prove how many page slots are free.
        front.write_window = checkpoint.then_some(WriteWindow {
            capacity: self.capacity,
            observed_empty,
        });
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
        front.write_window = None;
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
fn pipe_max_size() -> io::Result<usize> {
    fs::read_to_string("/proc/sys/fs/pipe-max-size")?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

/// Leave a cushion for partially used page slots. This is a room estimate, not an atomic-write guarantee.
fn fits(len: usize, room: usize) -> bool {
    len.saturating_add(2 * launcher::page_size()) <= room
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{io::Read, os::fd::OwnedFd};

    fn long_line() -> String {
        "x".repeat(libc::PIPE_BUF) + "\n"
    }

    fn pipe_with_line(occupied: bool, spare: usize) -> (io::PipeReader, PipeWriter) {
        let (reader, writer) = io::pipe().unwrap();
        let mut writer = File::from(OwnedFd::from(writer));
        if occupied {
            writer.write_all(b"x").unwrap();
        }
        let line = long_line();
        let pipe = PipeWriter {
            fd: Some(writer),
            // Simulate the reported capacity for preparation only; these tests don't write the line.
            capacity: line.len() + 2 * launcher::page_size() + spare,
            pending: [Pending::new("marker".into(), line)].into(),
            ..Default::default()
        };
        (reader, pipe)
    }

    fn prepared_checkpoint(occupied: bool) -> Vec<u8> {
        let (_reader, mut pipe) = pipe_with_line(occupied, 1);
        assert!(
            pipe.prepare_write(WritePolicy::Replay)
                .unwrap()
                .unwrap()
                .checkpoint
        );
        serde_json::to_vec(&pipe).unwrap()
    }

    fn repair_line(saved: &[u8], capacity: usize) -> String {
        let mut pipe: PipeWriter = serde_json::from_slice(saved).unwrap();
        pipe.capacity = capacity;
        pipe.repair("test", WritePolicy::Replay, &mut Tracker::fresh(0));
        let pending = pipe.pending.pop_front().unwrap();
        assert!(!pending.uncertain);
        assert!(pending.write_window.is_none());
        pending.line
    }

    #[test]
    fn a_frame_over_pipe_max_size_is_refused_without_a_resize_request() {
        let (_reader, mut pipe) = pipe_with_line(false, 0);
        pipe.resize = Some(|_, _| panic!("must not request a resize past the kernel limit"));
        let why = pipe.fit_line(usize::MAX).unwrap_err();
        assert!(why.contains("over fs.pipe-max-size"));
    }

    #[test]
    fn preparation_waits_for_a_fitting_frame_when_unread_data_leaves_too_little_room() {
        let (mut reader, mut pipe) = pipe_with_line(true, 0);
        assert!(pipe.prepare_write(WritePolicy::Replay).unwrap().is_none());
        reader.read_exact(&mut [0]).unwrap();
        assert!(pipe.prepare_write(WritePolicy::Replay).unwrap().is_some());
    }

    #[test]
    fn a_fitting_empty_attempt_replays_whole_even_if_capacity_shrinks() {
        assert_eq!(
            repair_line(&prepared_checkpoint(false), launcher::page_size()),
            long_line()
        );
    }

    #[test]
    fn a_frame_that_uses_the_entire_capacity_waits_for_empty_and_replays_whole() {
        let (mut reader, mut pipe) = pipe_with_line(true, 0);
        let line = long_line();
        pipe.capacity = line.len();
        assert!(pipe.prepare_write(WritePolicy::Replay).unwrap().is_none());
        reader.read_exact(&mut [0]).unwrap();
        assert!(pipe.prepare_write(WritePolicy::Replay).unwrap().is_some());
        let saved = serde_json::to_vec(&pipe).unwrap();
        assert_eq!(repair_line(&saved, launcher::page_size()), line);
    }

    #[test]
    fn a_part_full_pipe_is_not_proof_of_a_whole_large_write() {
        let line = long_line();
        let reopened = line.len() + 4 * launcher::page_size();
        assert_eq!(
            repair_line(&prepared_checkpoint(true), reopened),
            format!("\n{line}")
        );
    }

    #[test]
    fn an_old_uncertain_checkpoint_loads_without_a_write_window() {
        let line = long_line();
        let checkpoint = json!([{"marker":"marker", "line":line, "written":0, "uncertain":true}]);
        let reopened = line.len() + 4 * launcher::page_size();
        assert_eq!(
            repair_line(&serde_json::to_vec(&checkpoint).unwrap(), reopened),
            format!("\n{line}")
        );
    }
}
