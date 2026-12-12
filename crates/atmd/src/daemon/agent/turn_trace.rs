//! One run's trace journal and its shared status snapshot.

use super::{now_ms, nth};
use crate::harness;
use crate::pulse::Pulse;
use crate::store::Store;
use crate::track::{Hold, Tracker};
use crate::turn_ledger::TurnRecord;
use crate::turns::{Mark, Trace};
use atm_core::address::Address;
use atm_core::harness::{Event, Harness, TurnUsage};
use atm_core::id::{MessageId, ValidId};
use atm_core::registry::Record;
use atm_core::step::StepKind;
use atm_protocol::{ContextUsage, Ended};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// What the daemon shows of one agent, kept by its thread and read by the connections that follow it.
pub struct Live {
    pub trace: Trace,
    pub hold: Option<Hold>,
    /// The harness can end a turn and stay up.
    pub interrupt: bool,
    /// The latest harness measurement. After an atmd restart it may be absent until the next context event.
    pub context: Option<ContextUsage>,
    /// The messages to it the harness has not taken in, by id.
    pub untaken: Vec<MessageId>,
    /// The thread has ended: the agent stopped.
    pub gone: bool,
    /// A firing written to the harness and not yet answered: the turn it starts is the firing's, from before the
    /// harness says the turn began.
    pub firing: Option<MessageId>,
    /// From before writing the starter to the harness, through the end of the turn it owns.
    pub origin: TurnOrigin,
    /// Sticky across local turns, so a full status follower cannot miss an intervening fence.
    pub last_remote_turn: Option<(u64, ValidId)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TurnOrigin {
    Unknown,
    Local,
    Received(ValidId),
}

pub(super) struct TurnTrace {
    live: Arc<Mutex<Live>>,
    changed: Arc<Pulse>,
    marks: File,
    len: u64,
    harness: Option<Harness>,
    output: PathBuf,
    /// Completed marks waiting for the worker's checkpoint before the write-only ledger is appended.
    records: Vec<TurnRecord>,
}

impl TurnTrace {
    pub(super) fn open(
        record: &Record,
        path: &Path,
        len: u64,
        live: Arc<Mutex<Live>>,
        changed: Arc<Pulse>,
    ) -> io::Result<Self> {
        let marks = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)?;
        // A crash can leave a mark after the last committed checkpoint.
        if marks.metadata()?.len() > len {
            marks.set_len(len)?;
        }
        Ok(Self {
            live,
            changed,
            marks,
            len,
            harness: Harness::parse(&record.harness).ok(),
            output: record.output.clone(),
            records: Vec::new(),
        })
    }

    pub(super) fn journal_len(&self) -> u64 {
        self.len
    }

    pub(super) fn sync(&self, tracker: &Tracker, store: &Store) {
        let (firing, origin) = match tracker.active_or_pending_starter() {
            None => (None, TurnOrigin::Local),
            Some(id) => match store.starter_context(id) {
                Some((firing, peer)) => {
                    (firing, peer.map_or(TurnOrigin::Local, TurnOrigin::Received))
                }
                None => (None, TurnOrigin::Unknown),
            },
        };
        let untaken = tracker.untaken();
        let hold = tracker.hold().filter(|_| !tracker.open());
        let mut live = self.lock();
        if live.firing != firing
            || live.hold.as_ref() != hold
            || live.untaken != untaken
            || live.origin != origin
        {
            live.hold = hold.cloned();
            live.untaken = untaken;
            live.firing = firing;
            if live.origin != origin {
                if let TurnOrigin::Received(peer) = &origin {
                    let epoch = live
                        .last_remote_turn
                        .as_ref()
                        .map_or(1, |(n, _)| n.wrapping_add(1));
                    live.last_remote_turn = Some((epoch, peer.clone()));
                }
                live.origin = origin;
            }
            drop(live);
            self.changed.bump();
        }
    }

    pub(super) fn begin(
        &mut self,
        message: Option<String>,
        from: Option<Address>,
        schedule: Option<String>,
    ) -> io::Result<()> {
        let mark = self.lock().trace.begin(now_ms(), message, from, schedule);
        self.save_mark(&mark)
    }

    pub(super) fn attribute(
        &mut self,
        message: String,
        from: Option<Address>,
        schedule: Option<String>,
    ) -> io::Result<()> {
        let mark = self.lock().trace.attribute(message, from, schedule);
        if let Some(mark) = mark {
            self.save_mark(&mark)?;
        }
        Ok(())
    }

    pub(super) fn end(
        &mut self,
        record: &Record,
        how: Ended,
        usage: Option<TurnUsage>,
    ) -> io::Result<()> {
        let at = now_ms();
        let (mark, row) = {
            let mut live = self.lock();
            let Some(open) = live.trace.open().cloned() else {
                return Ok(());
            };
            let row = TurnRecord::new(record, open, at, &how, usage.clone().unwrap_or_default());
            let Some(mark) = live.trace.end(at, how, usage) else {
                return Ok(());
            };
            (mark, row)
        };
        self.save_mark(&mark)?;
        self.records.push(row);
        Ok(())
    }

    pub(super) fn flush_ledger(&mut self, state: &Path) {
        // Only after the checkpoint that commits the marks: if it is lost, output is replayed and the marks are
        // written again. A crash between the checkpoint and the append can lose a row, not duplicate it.
        for row in self.records.drain(..) {
            if let Err(error) = row.append(state) {
                eprintln!("atmd: cannot append a turn record: {error}");
            }
        }
    }

    pub(super) fn step(&self, kind: StepKind, offset: u64, nth: usize) {
        self.show(|live| live.trace.step(kind, offset, nth));
    }

    pub(super) fn context(&self, used: u64, window: u64) {
        self.show(|live| live.context = Some(context_usage(used, window)));
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes what the daemon shows of this agent, and tells those following it.
    fn show(&self, change: impl FnOnce(&mut Live)) {
        change(&mut self.lock());
        self.changed.bump();
    }

    /// Saves a turn's mark at the end of the `turns` file.
    fn save_mark(&mut self, mark: &Mark) -> io::Result<()> {
        let mut line = serde_json::to_vec(mark)?;
        line.push(b'\n');
        self.marks.write_all(&line)?;
        // On disk before the checkpoint that counts it, or a crash could leave the count past the file's end.
        self.marks.sync_data()?;
        self.len += line.len() as u64;
        self.changed.bump();
        Ok(())
    }

    /// The trace as it stood: the saved marks, and the steps of the output read so far, read again from its start
    /// by a dialect of its own.
    pub(super) fn rebuild(
        &self,
        tracker: &mut Tracker,
        store: &Store,
        offset: u64,
        steps_from: Option<u64>,
    ) -> io::Result<()> {
        let mut saved = String::new();
        (&self.marks).seek(SeekFrom::Start(0))?;
        (&self.marks).read_to_string(&mut saved)?;
        let mut marks = Vec::new();
        for line in saved.lines() {
            match serde_json::from_str::<Mark>(line) {
                Ok(mark) => marks.push(mark),
                Err(error) => eprintln!("{}: skipping a turn mark: {error}", self.output.display()),
            }
        }
        let mut steps = Vec::new();
        let dialect = self.harness.and_then(harness::dialect);
        let mut context = None;
        if let Some(mut dialect) = dialect {
            // The same lines the live dialect has counted steps over, so the numbers agree.
            let from = steps_from.unwrap_or(0).min(offset);
            let mut file = File::open(&self.output)?;
            file.seek(SeekFrom::Start(from))?;
            let mut output = BufReader::new(file.take(offset - from));
            let (mut offset, mut line) = (from, Vec::new());
            loop {
                line.clear();
                let n = output.read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                let mut results = 0;
                for event in dialect.read(&String::from_utf8_lossy(&line)) {
                    match event {
                        Event::Step(kind) => {
                            let nth = nth(&kind, &mut results);
                            steps.push((kind, offset, nth));
                        }
                        Event::Context { used, window } => {
                            context = Some(context_usage(used, window));
                        }
                        _ => (),
                    }
                }
                offset += n as u64;
            }
        }
        let trace = Trace::rebuild(marks, steps);
        // Older workers opened a harness-started turn only in the trace.
        if trace.open().is_some() && !tracker.open() {
            tracker.begin_own();
        }
        {
            let mut live = self.lock();
            live.trace = trace;
            live.context = context;
        }
        self.sync(tracker, store);
        self.changed.bump();
        Ok(())
    }
}

fn context_usage(used: u64, window: u64) -> ContextUsage {
    let percent = used
        .saturating_mul(100)
        .checked_div(window)
        .map(|percent| percent.min(100) as u8);
    ContextUsage {
        used,
        window,
        percent,
    }
}
