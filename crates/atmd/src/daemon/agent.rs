//! One thread per agent: follows its output, feeds the dialect and the tracker, writes its pipe.

mod delivery;
mod handle;
mod held;
use delivery::Inbox;
pub use delivery::{gone, Ctx, Delivery, FiringEnd, FiringNotice, Firings, NoFirings};
pub(super) use delivery::{respond, tell, tell_owed};
pub(super) use handle::spawn_after;
pub use handle::{spawn, AgentRun, Handle};

use crate::seat_runtime;
use crate::seats::SeatStore;
use crate::track::{Action, Control, Tracker};
mod turn_trace;
use atm_core::address::Address;
use atm_core::harness::{Commands, Dialect, Event, Setting, TurnUsage, UsageScope, WritePolicy};
use atm_core::id::{MessageId, SeatName};
use atm_core::limits::TICK;
use atm_core::message::Message;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atm_core::render::{self, How, View};
use atm_core::seat::SeatBrief;
use atm_core::step::StepKind;
use atm_protocol::{code, Ended, WireError};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use turn_trace::TurnTrace;
pub use turn_trace::{Live, TurnOrigin};

mod pipe_writer;
use pipe_writer::{PipeWriter, WriteResult};
/// How long an interrupt request waits for its outcome; an interrupt line unanswered by then is let go.
pub const INTERRUPT_WAIT: Duration = Duration::from_secs(10);

/// The open turn's number, or why it was not interrupted.
/// The turn the interrupt ended and the number of messages kept by the harness.
pub type Interrupting = Result<(u64, usize), WireError>;

enum Note {
    Offer(Message),
    Firing(Message),
    Skip(u64),
    Restore(Message),
    Edit {
        edit: super::route::Edit,
        reply: mpsc::Sender<Result<Message, WireError>>,
    },
    DrainOutput(mpsc::Sender<bool>),
    Restart(mpsc::Sender<()>),
    CancelRestart,
    Quiet(Option<u64>),
    Interrupt {
        by: Address,
        hold_until: Option<u64>,
        /// When the request gives up waiting for its outcome.
        gives_up: u64,
        reply: mpsc::Sender<Interrupting>,
    },
    Halt {
        end_turn: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct Saved {
    run: ProcId,
    offset: u64,
    tracker: Tracker,
    dialect: serde_json::Value,
    #[serde(rename = "pending")]
    pipe: PipeWriter,
    /// How much of the `turns` file goes with this state. A mark written after it is written again when the
    /// output line behind it is read again.
    #[serde(default)]
    marks: u64,
    /// Where in the output the dialect began to number steps: the start of the run, unless atmd first met the agent
    /// part-way through it. `None`: saved before steps were numbered, so they count from where reading resumes.
    #[serde(default)]
    steps_from: Option<u64>,
    /// A turn ended: the dialect's after-turn statistics question is owed. Saved, so a restart just after a turn
    /// still asks it.
    #[serde(default)]
    asking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<Parked>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollover_note: Option<String>,
    /// The marker of the dialect's opening lines, once they are queued. Saved with the pipe, so a restart knows
    /// them from an opening never made: one still queued goes out as it is, one written whole is in the pipe for the
    /// harness to answer, and neither is made a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opening: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held: Option<held::Spell>,
}

#[derive(Serialize, Deserialize)]
struct Parked {
    login: PathBuf,
    observed: u64,
    reset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default)]
    attempted: Vec<PathBuf>,
}

pub(super) fn parked(path: &Path, run: ProcId) -> io::Result<bool> {
    Ok(load(path)?.is_some_and(|s| s.run == run && s.parked.is_some()))
}

fn load(path: &Path) -> io::Result<Option<Saved>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct Worker {
    ctx: Ctx,
    record: Record,
    login: Option<PathBuf>,
    replacing: Option<mpsc::Receiver<Switch>>,
    me: Address,
    id: String,
    path: PathBuf,
    state: Saved,
    last_saved: Vec<u8>,
    dialect: Box<dyn Dialect>,
    output: BufReader<File>,
    /// The seat the agent sits in, from its record: its brief goes into the first message's intro.
    seat: Option<SeatName>,
    trace: TurnTrace,
    harness: String,
    /// Interrupt requests waiting on the harness's answer to the interrupt line. Not saved: a restart has lost
    /// their callers.
    asked: Vec<Asked>,
    /// Explicit restart is an in-memory request, not a subscription rollover.
    restart: Option<Restart>,
    delivery_refusal: Option<MessageId>,
    held_retry_at: u64,
}

enum Restart {
    Waiting(mpsc::Sender<()>),
    Ready,
}

/// Result handed back by the thread that owns the process change.
enum Switch {
    Busy,
    Failed(PathBuf),
    Done,
}

/// An interrupt request, answered once its outcome is known.
struct Asked {
    /// The interrupt line whose answer it waits for. `None`: the harness said yes, and it waits for the turn's end.
    marker: Option<String>,
    /// The turn open when it was made.
    turn: u64,
    hold: bool,
    reply: mpsc::Sender<Interrupting>,
}

impl Worker {
    fn open(
        ctx: Ctx,
        record: &Record,
        mut dialect: Box<dyn Dialect>,
        fresh: bool,
        live: Arc<Mutex<Live>>,
    ) -> io::Result<(Self, bool)> {
        let path = ctx.paths.delivery(&record.id);
        let login = ctx
            .daemon
            .upgrade()
            .and_then(|d| super::rollover::login(&d, record));
        let mut prior = load(&path)?;
        let carried = prior
            .as_ref()
            .is_some_and(|s| s.run != record.launcher && s.parked.is_some());
        let saved = if carried {
            None
        } else {
            prior.take().filter(|saved| saved.run == record.launcher)
        };
        let resumed = saved.is_some();
        let parked = saved.as_ref().is_some_and(|s| s.parked.is_some());
        let mut output = BufReader::new(File::open(if parked {
            Path::new("/dev/null")
        } else {
            &record.output
        })?);
        let state = match saved {
            Some(mut state) => {
                dialect.restore(&state.dialect);
                if dialect.restored_without_steps() {
                    // The turn marks so far count no steps: reading the older output again would put every
                    // earlier turn's steps into the latest one.
                    state.steps_from = Some(state.offset);
                }
                state
            }
            None => {
                let offset = if fresh || carried {
                    0
                } else {
                    output.get_ref().metadata()?.len()
                };
                if offset != 0 {
                    dialect.joined_mid_run();
                }
                Saved {
                    run: record.launcher,
                    offset,
                    tracker: Tracker::fresh(ctx.store.last_number()),
                    dialect: dialect.save(),
                    pipe: PipeWriter::default(),
                    marks: 0,
                    steps_from: None,
                    asking: false,
                    parked: None,
                    rollover_note: None,
                    opening: None,
                    held: None,
                }
            }
        };
        let mut state = state;
        if let Some(Saved {
            parked: Some(park),
            tracker,
            held,
            ..
        }) = prior.filter(|_| carried)
        {
            state.tracker = tracker;
            state.held = held;
            let login = login.as_deref().unwrap_or(Path::new("default")).display();
            state.rollover_note=Some(format!("New session after the subscription limit at {}: {} → {login}. Your handover note may be behind; check work already done before repeating it.",park.observed,park.login.display()));
        }
        state.steps_from.get_or_insert(state.offset);
        output.seek(SeekFrom::Start(state.offset))?;
        let trace = TurnTrace::open(
            record,
            &path.with_file_name("turns"),
            state.marks,
            live,
            Arc::clone(&ctx.changed),
        )?;
        let mut worker = Self {
            ctx,
            login,
            record: record.clone(),
            replacing: None,
            me: Address::Agent(record.id.to_string()),
            id: record.id.to_string(),
            path,
            state,
            last_saved: Vec::new(),
            dialect,
            output,
            seat: record.seat.clone(),
            trace,
            harness: record.harness.clone(),
            asked: Vec::new(),
            restart: None,
            delivery_refusal: None,
            held_retry_at: 0,
        };
        if resumed {
            worker.last_saved = serde_json::to_vec(&worker.state)?;
        } else {
            worker.checkpoint()?;
        }
        worker.state.pipe.open(&record.input)?;
        // Establish provenance only after all fallible worker initialization, before handling any input.
        worker.trace.sync(&worker.state.tracker, &worker.ctx.store);
        Ok((worker, resumed || carried && !fresh))
    }

    fn checkpoint(&mut self) -> io::Result<()> {
        self.state.marks = self.trace.journal_len();
        self.state.dialect = self.dialect.save();
        let bytes = serde_json::to_vec(&self.state)?;
        if self.last_saved != bytes {
            crate::fs_atomic::write_private(&self.path, &bytes)?;
            self.last_saved = bytes;
        }
        self.trace.flush_ledger(&self.ctx.paths.root);
        Ok(())
    }

    fn rebuild(&mut self) -> io::Result<()> {
        self.trace.rebuild(
            &mut self.state.tracker,
            &self.ctx.store,
            self.state.offset,
            self.state.steps_from,
        )
    }

    fn run(&mut self, rx: mpsc::Receiver<Note>, resumed: bool) -> io::Result<()> {
        if self.state.parked.is_none() {
            self.rebuild()?;
        }
        let mut first = if resumed { self.recover(&rx)? } else { None };
        loop {
            self.read_output(false)?;
            for note in first.take().into_iter().chain(rx.try_iter()) {
                if let Note::Halt { end_turn } = note {
                    self.read_output(false)?;
                    if end_turn {
                        self.trace.end(&self.record, Ended::Stopped, None)?;
                    }
                    return self.checkpoint();
                }
                self.apply(note)?;
            }
            // Finish a turn in progress (including a starter already in the pipe), but dispatch no new messages
            // or subscription rollover after a restart request. The coordinator stops the process, not this worker.
            if self.state.parked.is_some()
                || !self.state.tracker.open()
                    && self.state.tracker.active_or_pending_starter().is_none()
            {
                self.ready_to_restart();
            }
            if self.restart_ready() || self.restart.is_none() && self.parked_tick()? {
                self.checkpoint()?;
            } else {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(io::Error::other)?;
                self.give_up(millis(now));
                if self.restart.is_none() {
                    self.dispatch(millis(now))?;
                }
                self.write_pending()?;
            }
            if !self.restart_ready() {
                self.observe_delivery(now_ms())?;
            }
            first = match rx.recv_timeout(TICK) {
                Ok(note) => Some(note),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Note::Halt { end_turn: false }),
            };
        }
    }

    fn dispatch(&mut self, now: u64) -> io::Result<()> {
        if !self.session_open() {
            return Ok(());
        }
        // Into an open turn only a slip is due: a harness that takes nothing mid-turn is offered none, and what
        // waits starts the next turn.
        if self.dialect.mid_turn() || !self.state.tracker.open() {
            let facts = Inbox {
                ctx: &self.ctx,
                me: &self.me,
            };
            let actions = self
                .state
                .tracker
                .due(now, millis(self.ctx.timeout), &facts);
            self.actions(actions)?;
        }
        // A line not yet sent whose message waits again (given back, or let go) is not to be sent.
        self.state.pipe.withdraw_unsent(&mut *self.dialect, |p| {
            !p.control && !self.state.tracker.is_written(&p.marker)
        });
        self.after_turn();
        Ok(())
    }

    /// Whether the dialect can make a message's line. A dialect that opens its session first has its opening lines
    /// written once, ahead of everything, and no message is formatted until the harness has answered them.
    fn session_open(&mut self) -> bool {
        let Some(session) = self.dialect.session() else {
            return true;
        };
        if session.opened() {
            return true;
        }
        self.adopt_opening();
        if self.state.opening.is_none() {
            self.open_session(false);
        }
        false
    }

    /// Names an opening that is in the pipe though the saved state names none: one saved before the marker was
    /// kept. Without a session the pipe holds nothing else (an interrupt needs an open turn, the after-turn question
    /// an ended one), so what is in it is the opening and is not made a second time.
    /// It relies on a marker, once set, never being cleared (an opening asked again replaces it) and on a session,
    /// once open, staying open: were either to change, a queued message could be taken for the opening.
    fn adopt_opening(&mut self) {
        if self.state.opening.is_none() && self.dialect.session().is_some_and(|s| !s.opened()) {
            self.state.opening = self.state.pipe.pending.front().map(|p| p.marker.clone());
        }
    }

    /// Queues the dialect's opening lines. `again`: after an opening that may be in the pipe in part, so a newline
    /// first ends that fragment, as a replayed message's does.
    fn open_session(&mut self, again: bool) {
        let Some(session) = self.dialect.session() else {
            return;
        };
        let mut line = session.open(&self.record.dir);
        if again {
            line.insert(0, '\n');
        }
        let marker = self.state.tracker.marker();
        self.state.pipe.question(marker.clone(), line);
        self.state.opening = Some(marker);
    }

    fn restart_ready(&self) -> bool {
        matches!(self.restart, Some(Restart::Ready))
    }

    fn ready_to_restart(&mut self) {
        if !self.restart_ready() {
            self.restart = match self.restart.take() {
                Some(Restart::Waiting(ready)) if ready.send(()).is_ok() => Some(Restart::Ready),
                _ => None,
            };
        }
    }

    fn recover(&mut self, rx: &mpsc::Receiver<Note>) -> io::Result<Option<Note>> {
        self.read_output(true)?;
        // A replacement may have reached the log just before a crash. In that case the old
        // tracker and FIFO frame must be repaired before the first recovery write, not at the replay cut.
        for (old, new) in self
            .ctx
            .store
            .edits_after(self.state.tracker.mark(), &self.me)
        {
            if let Some(marker) = self.state.tracker.marker_for(old).map(str::to_owned) {
                if !self.state.pipe.is_unsent(&marker) {
                    return Err(io::Error::other(format!(
                        "can't safely recover withdrawn frame for {old}"
                    )));
                }
                self.rewind_edit(&marker);
            }
            self.state.tracker.replace_waiting(old, new);
        }
        self.state.tracker.disable_written_edits();
        self.repair_pending()?;
        // A control saved unsent whose request has given up meanwhile is not to be sent.
        self.give_up(now_ms());
        self.write_pending()?;
        let end = Instant::now() + Duration::from_secs(1);
        let mut buffered = Vec::new();
        let mut halt = None;
        while Instant::now() < end {
            let wait = end.saturating_duration_since(Instant::now()).min(TICK);
            match rx.recv_timeout(wait) {
                Ok(note @ Note::Halt { .. }) => {
                    halt = Some(note);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    halt = Some(Note::Halt { end_turn: false });
                    break;
                }
                Ok(note) => buffered.push(note),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            self.read_output(false)?;
            self.give_up(now_ms());
            self.write_pending()?;
        }
        // The snapshot includes sends made while the handle was being registered. A skip
        // buffered before the cut consumes just that message, not the preceding gap.
        let replay = self.ctx.delivery.synchronized(|| {
            let replay = self.ctx.store.after(self.state.tracker.mark());
            for note in rx.try_iter() {
                if matches!(note, Note::Halt { .. }) {
                    halt = Some(note);
                    break;
                }
                buffered.push(note);
            }
            replay
        });
        let mark = replay
            .last()
            .map_or(self.state.tracker.mark(), Message::number);
        if halt.is_none() && self.state.parked.is_none() {
            let actions = self.state.tracker.resume();
            self.actions(actions)?;
        }
        let skipped: HashSet<_> = buffered
            .iter()
            .filter_map(|note| match note {
                Note::Skip(number) => Some(*number),
                _ => None,
            })
            .collect();
        for m in &replay {
            if m.to != self.me {
                continue;
            }
            if skipped.contains(&m.number()) {
                self.state.tracker.skip(m.number());
            } else {
                self.offer(m);
            }
        }
        for note in buffered {
            if !matches!(&note, Note::Offer(m) if m.number() <= mark) {
                self.apply(note)?;
            }
        }
        Ok(halt)
    }

    fn offer(&mut self, message: &Message) {
        // A replacement stays in the same waiting slot, not a gap in delivery.
        if message.edits.is_none() {
            self.before_new_delivery();
        }
        self.state.tracker.offer(message);
    }

    /// Callers act on `Halt` themselves; one reaching here is a bug in the loop.
    fn apply(&mut self, note: Note) -> io::Result<()> {
        match note {
            Note::Offer(m) => self.offer(&m),
            Note::Firing(m) => {
                self.before_new_delivery();
                self.state.tracker.offer_firing(&m);
            }
            Note::Skip(n) => self.state.tracker.skip(n),
            Note::Restore(m) => {
                self.before_new_delivery();
                self.state.tracker.restore(&m);
            }
            Note::Edit { edit, reply } => {
                self.read_output(false)?;
                let _ = reply.send(self.edit(edit));
            }
            Note::DrainOutput(done) => {
                self.read_output(false)?;
                self.checkpoint()?;
                // The launcher exited; any pending restart can now take over even without a normal turn end.
                self.ready_to_restart();
                let _ = done.send(self.restart_ready());
            }
            Note::Restart(ready) => {
                self.restart = Some(Restart::Waiting(ready));
                for marker in self.state.pipe.withdraw_unsent(&mut *self.dialect, |p| {
                    !p.control && !p.line.starts_with('\n')
                }) {
                    self.state.tracker.withdraw_unsent(&marker);
                }
                self.trace.sync(&self.state.tracker, &self.ctx.store);
            }
            Note::CancelRestart => self.restart = None,
            Note::Quiet(until) => self.state.tracker.quiet(until),
            Note::Interrupt {
                by,
                hold_until,
                gives_up,
                reply,
            } => self.interrupt(by, hold_until, gives_up, reply),
            Note::Halt { .. } => return Err(io::Error::other("halt reached apply")),
        }
        Ok(())
    }

    /// The routing cut and the only worker that can read receipts or write this pipe are both
    /// ours here. No writer can advance between checking the old frame and withdrawing it.
    fn edit(&mut self, edit: super::route::Edit) -> Result<Message, WireError> {
        use super::{internal, refused, route};
        let d = self
            .ctx
            .daemon
            .upgrade()
            .ok_or_else(|| refused("daemon stopped"))?;
        let delivery = self.ctx.delivery.clone();
        delivery.synchronized(|| {
            let id = route::edit_target(&d, &edit)?;
            let run = d
                .router()
                .agent(&id)
                .filter(|run| id == self.id && run.run() == self.record.launcher)
                .ok_or_else(|| refused("the recipient's run changed before the edit"))?;
            let marker = self.edit_marker(edit.id)?.map(str::to_owned);
            // Durable commit first: on a failed append the old frame still waits. Recovery deals
            // with the converse (the log commit succeeding just before an old checkpoint is saved).
            let new = self
                .ctx
                .store
                .append_edit(edit.id, edit.body, edit.sent_at)
                .map_err(internal)?;
            if let Some(marker) = marker {
                self.rewind_edit(&marker);
            }
            self.state.tracker.replace_waiting(edit.id, new.id);
            // Advance the high-water mark through the mailbox, after any earlier offers already queued.
            run.skip(new.number());
            Ok(new)
        })
    }

    fn edit_marker(&self, id: atm_core::id::MessageId) -> Result<Option<&str>, WireError> {
        self.state
            .tracker
            .edit_place(id)
            .filter(|marker| marker.is_none_or(|m| self.state.pipe.is_unsent(m)))
            .ok_or_else(|| super::route::already_taken(id))
    }

    fn rewind_edit(&mut self, marker: &str) {
        for frame in self.state.pipe.rewind_from(&mut *self.dialect, marker) {
            self.state.tracker.withdraw_unsent(&frame);
        }
    }

    /// Ends the open turn for `by`: the harness's interrupt line goes ahead of every message waiting to be written.
    /// `reply` has the outcome once it is known; a line written for it is waited on until `gives_up`.
    fn interrupt(
        &mut self,
        by: Address,
        hold_until: Option<u64>,
        gives_up: u64,
        reply: mpsc::Sender<Interrupting>,
    ) {
        let refused = |message: String| WireError::new(code::REFUSED, message);
        if !self.state.tracker.open() {
            let _ = reply.send(Err(refused(format!(
                "{} is idle: no turn to interrupt",
                self.id
            ))));
            return;
        }
        self.give_up(now_ms());
        let Some(interrupter) = self.dialect.interrupter() else {
            let _ = reply.send(Err(refused(cannot_interrupt(&self.harness, &self.id))));
            return;
        };
        // One interrupt line at a time. After the harness answers, only the turn's end is still owed.
        let (marker, line) = match self.state.tracker.control() {
            Some(Control::Sent(marker)) => (Some(marker.clone()), None),
            Some(Control::Answered) => (None, None),
            None => {
                let marker = self.state.tracker.marker();
                self.state
                    .pipe
                    .interrupt(marker.clone(), interrupter.interrupt(&marker));
                (Some(marker.clone()), Some((marker, gives_up)))
            }
        };
        // A message not yet sent waits again, so the interrupter speaks first.
        for dropped in self.state.pipe.withdraw_unsent(&mut *self.dialect, |p| {
            !p.control && !p.line.starts_with('\n')
        }) {
            self.state.tracker.withdraw_unsent(&dropped);
        }
        self.state.tracker.interrupt(by, hold_until, line);
        self.asked
            .retain(|asked| asked.marker.is_none() || asked.marker == marker);
        let turn = self.trace.lock().trace.open().map_or(0, |open| open.turn);
        self.asked.push(Asked {
            marker,
            turn,
            hold: hold_until.is_some(),
            reply,
        });
    }

    /// Lets go of an interrupt line whose request has given up (see [`Tracker::give_up`]); one not yet sent is
    /// never sent, late.
    fn give_up(&mut self, now: u64) {
        if let Some(marker) = self.state.tracker.give_up(now) {
            self.state
                .pipe
                .withdraw_unsent(&mut *self.dialect, |p| p.marker == marker);
        }
    }

    /// The harness answered the interrupt line `marker`, with `error` if it would not end the turn: the requests
    /// waiting on it have their outcome, a refusal at once, a yes once the turn it ends has ended.
    fn interrupt_answered(&mut self, marker: &str, error: Option<&str>) {
        let running = self.state.tracker.open();
        if !self
            .state
            .tracker
            .answered(marker, error.is_some(), running)
        {
            return;
        }
        let (asked, rest): (Vec<Asked>, _) = std::mem::take(&mut self.asked)
            .into_iter()
            .partition(|asked| asked.marker.as_deref() == Some(marker));
        self.asked = rest;
        let ending = self.state.tracker.control() == Some(&Control::Answered);
        for mut asked in asked {
            match error {
                Some(why) => {
                    let why = format!(
                        "{} would not end {}'s turn {}: {why}",
                        self.harness, self.id, asked.turn
                    );
                    let _ = asked.reply.send(Err(WireError::new(code::REFUSED, why)));
                }
                None if ending => {
                    asked.marker = None;
                    self.asked.push(asked);
                }
                None => {
                    let _ = asked.reply.send(self.interrupted(asked.turn, asked.hold));
                }
            }
        }
    }

    /// The turn the harness said yes to ending has ended: the requests waiting for that have their outcome.
    fn interrupt_ended(&mut self) {
        if self.state.tracker.control() == Some(&Control::Answered) {
            return;
        }
        let (ended, rest): (Vec<Asked>, _) = std::mem::take(&mut self.asked)
            .into_iter()
            .partition(|asked| asked.marker.is_none());
        self.asked = rest;
        for asked in ended {
            let _ = asked.reply.send(self.interrupted(asked.turn, asked.hold));
        }
    }

    /// The turn an interrupt asked during turn `turn` ended: the first since that ended interrupted (a slip the
    /// harness began before it read the interrupt may be the one). Else turn `turn` ended on its own before the
    /// interrupt reached it.
    fn interrupted(&self, turn: u64, hold: bool) -> Interrupting {
        let live = self.trace.lock();
        let trace = &live.trace;
        let ended = (turn..=trace.latest())
            .find(|n| matches!(trace.ended(*n), Some(Ended::Interrupted { .. })));
        if let Some(n) = ended {
            let kept = self.state.tracker.hold().map_or(0, |hold| hold.kept.len());
            return Ok((n, kept));
        }
        let how = match trace.ended(turn) {
            Some(Ended::Answered) => "answered".to_owned(),
            Some(Ended::Error { why }) => format!("error: {why}"),
            Some(Ended::Stopped) => "stopped".to_owned(),
            Some(Ended::Interrupted { .. }) | None => "gone".to_owned(),
        };
        let held = if hold {
            "; what waits for it is held for you all the same"
        } else {
            ""
        };
        Err(WireError::new(
            code::REFUSED,
            format!(
                "{}'s turn {turn} ended on its own ({how}) before the interrupt reached it{held}",
                self.id
            ),
        ))
    }

    /// After a turn ends, the dialect's question for an idle agent; only once delivery has had its chance, so it
    /// never goes ahead of a message: with one written or a turn begun, this turn's question is not asked. It waits
    /// for the harness to settle.
    fn after_turn(&mut self) {
        let stats = self.dialect.turn_stats();
        if stats.is_some_and(|s| !s.settled()) || !std::mem::take(&mut self.state.asking) {
            return;
        }
        if !self.state.tracker.idle() || !self.state.pipe.is_empty() {
            return;
        }
        if let Some(stats) = stats {
            let line = stats.after_turn();
            let marker = self.state.tracker.marker();
            self.state.pipe.question(marker, line);
        }
    }

    fn read_output(&mut self, reconcile: bool) -> io::Result<()> {
        let mut line = Vec::new();
        loop {
            if self.state.parked.is_some() || self.restart_ready() {
                return Ok(());
            }
            line.clear();
            let n = self.output.read_until(b'\n', &mut line)?;
            if n == 0 {
                return Ok(());
            }
            if !line.ends_with(b"\n") {
                self.output.seek(SeekFrom::Start(self.state.offset))?;
                return Ok(());
            }
            let offset = self.state.offset;
            let mut results = 0;
            let mut usage = None;
            for event in self.dialect.read(&String::from_utf8_lossy(&line)) {
                if let Event::Step(kind) = event {
                    // A turn the harness began itself, with no message of atm's behind it (claude does, when a
                    // background task it ran ends; capture-interaction.md): shown, and saved, all the same, and
                    // open to delivery as any turn is.
                    if !self.state.tracker.open() {
                        self.state.tracker.begin_own();
                        self.trace.begin(None, None, None)?;
                    }
                    let nth = nth(&kind, &mut results);
                    self.trace.step(kind, offset, nth);
                    continue;
                }
                if let Event::Context { used, window } = event {
                    self.trace.context(used, window);
                    continue;
                }
                if let Event::TurnUsage(report) = event {
                    usage = Some(report);
                    continue;
                }
                if reconcile || self.dialect.write_policy() == WritePolicy::HoldUncertain {
                    // Output wins over an older snapshot, including Taken after an
                    // uncertain write stopped a no-receipt dialect's queue.
                    if let Event::Received { marker }
                    | Event::Taken { marker }
                    | Event::Refused { marker, .. } = &event
                    {
                        self.state.pipe.acknowledged(marker);
                    }
                }
                let finishing = self.restart.is_some() && self.state.tracker.open();
                let report = matches!(event, Event::Answered { .. } | Event::UsageLimit { .. })
                    .then(|| usage.take())
                    .flatten();
                self.track(event, report)?;
                if finishing && !self.state.tracker.open() && self.state.parked.is_none() {
                    // The final answer has been stored and routed. Do not advance into a second turn.
                    self.ready_to_restart();
                    break;
                }
            }
            self.state.offset += n as u64;
            // Commit a park and the mark it writes only at the line boundary, so the saved cursor cannot
            // skip any event from an unfinished line. This still precedes any process replacement.
            if self.state.parked.is_some() {
                self.checkpoint()?;
                self.ready_to_restart();
                return Ok(());
            }
        }
    }

    /// The seat's brief, read now, so a new run sees the notes the last one left. A seat whose files cannot be read
    /// still gets its message, without the brief.
    fn brief(&self) -> Option<SeatBrief> {
        let name = self.seat.as_ref()?;
        let store = SeatStore::new(self.ctx.paths.clone());
        let mut brief = store
            .build_brief(name)
            .inspect_err(|error| eprintln!("{}: no brief for seat {name}: {error}", self.id))
            .ok()?;
        let runtime = self.ctx.paths.seat_runtime(&self.record.id);
        brief.fallback_soul = seat_runtime::load_fallback_soul(&runtime)
            .inspect_err(|error| eprintln!("{}: cannot read fallback soul: {error}", self.id))
            .ok()
            .flatten();
        brief.schedules = self.ctx.firings.lines(name);
        if let Some(note) = &self.state.rollover_note {
            brief.handover.push_str(&format!("\n{note}"));
        }
        Some(brief)
    }

    fn track_event(&mut self, event: Event) -> io::Result<()> {
        self.track(event, None)
    }

    fn track(&mut self, event: Event, report: Option<TurnUsage>) -> io::Result<()> {
        if let Event::UsageLimit { scope, reset_at_ms } = &event {
            if let (Some(d), Some(login)) = (self.ctx.daemon.upgrade(), self.login.clone()) {
                // A refusing message can name an alias instead of the ID from system/init.
                // Prefer the resolved run model, then the configured model before the first init.
                let run_model = self
                    .dialect
                    .current_model()
                    .or(self.record.model.as_deref());
                let observed_at = Instant::now();
                let observed = now_ms();
                let login_mark = (None, *reset_at_ms);
                let mark = match scope {
                    UsageScope::Login => Some(login_mark),
                    UsageScope::LoginUnlessModelFull => Some(
                        run_model
                            .and_then(|model| {
                                let reset = super::usage::full_model_reset(
                                    &d,
                                    &login,
                                    model,
                                    observed_at,
                                    observed,
                                )?;
                                Some((Some(model), reset))
                            })
                            .unwrap_or(login_mark),
                    ),
                    UsageScope::Model(reported) => run_model
                        .or(reported.as_deref())
                        .map(|model| (Some(model), *reset_at_ms)),
                };
                // Without the name for a scoped refusal, report the turn error but don't mark the login.
                if let Some((model, reset)) = mark {
                    if self.seat.is_some() {
                        self.stage_park(login, model.map(str::to_owned), observed, reset, report)?;
                        return Ok(());
                    }
                    d.logins.mark(&login, model, observed, reset)?;
                }
            }
        }
        if let Event::Setting(setting) = event {
            self.set(setting);
            return Ok(());
        }
        if let Event::Interrupt { marker, error } = &event {
            self.interrupt_answered(marker, error.as_deref());
            return Ok(());
        }
        match &event {
            Event::Taken { marker } if self.state.tracker.is_written(marker) => {
                self.delivery_progress();
            }
            Event::Refused { marker, .. } => {
                self.delivery_refusal = self.state.tracker.written_message(marker);
            }
            _ => {}
        }
        let facts = Inbox {
            ctx: &self.ctx,
            me: &self.me,
        };
        let open = self.state.tracker.open();
        let previous_starter = self.state.tracker.starter().copied();
        // How the turn ends, if this event ends it: an abort after an interrupt is the interrupt.
        let failed = match &event {
            Event::UsageLimit { .. } => Some(Ended::Error {
                why: atm_core::harness::USAGE_LIMIT.into(),
            }),
            Event::Answered {
                error: Some(why), ..
            } => Some(match self.state.tracker.interrupting() {
                Some(by) if why == atm_core::harness::ABORTED => {
                    Ended::Interrupted { by: by.clone() }
                }
                _ => Ended::Error { why: why.clone() },
            }),
            _ => None,
        };
        let actions = self.state.tracker.event(event, &facts);
        let mut cost = None;
        if let Some(starter) = self
            .state
            .tracker
            .starter()
            .filter(|_| previous_starter.is_none())
        {
            let started = self.ctx.store.get(starter);
            if let Some(firing) = started.as_ref().filter(|m| m.firing.is_some()) {
                self.ctx.firings.taken(firing);
            }
            let schedule = started
                .as_ref()
                .and_then(|m| m.firing.as_ref())
                .map(|f| f.schedule.to_string());
            let from = started.map(|m| m.from).filter(|_| schedule.is_none());
            if open {
                self.trace.attribute(starter.to_string(), from, schedule)?;
            } else {
                self.trace
                    .begin(Some(starter.to_string()), from, schedule)?;
            }
        } else if open && !self.state.tracker.open() {
            self.state.asking = true;
            cost = report.as_ref().and_then(|usage| usage.cost);
            self.trace
                .end(&self.record, failed.unwrap_or(Ended::Answered), report)?;
            self.interrupt_ended();
        }
        self.act(actions, cost)
    }

    fn actions(&mut self, actions: Vec<Action>) -> io::Result<()> {
        self.act(actions, None)
    }

    fn act(&mut self, actions: Vec<Action>, cost: Option<f64>) -> io::Result<()> {
        self.trace.sync(&self.state.tracker, &self.ctx.store);
        for action in actions {
            match action {
                Action::Write {
                    marker,
                    id,
                    how,
                    intro,
                } => {
                    if self.state.pipe.contains(&marker) {
                        continue;
                    }
                    if let Some(message) = self.ctx.store.get(&id).filter(|m| !m.withdrawn) {
                        // A person's command goes as the bare text, or not at all where the harness cannot run it.
                        if let Some(command) = self.ctx.command(&message) {
                            if let Some(why) = self.cannot_run(command) {
                                self.state.tracker.forget(&marker);
                                respond(&self.ctx, &self.me, &id, why, true, Vec::new())?;
                                continue;
                            }
                            let line = self.dialect.line(&marker, command, false);
                            self.state.pipe.enqueue(&mut *self.dialect, marker, line);
                            continue;
                        }
                        let line = match self.message_line(&marker, &message, how, intro) {
                            Ok(line) => line,
                            Err(error) => {
                                self.state.tracker.return_unsent_fyis(&marker);
                                self.track_event(Event::Refused {
                                    marker,
                                    why: format!(
                                        "could not make the attachments readable: {error}"
                                    ),
                                })?;
                                continue;
                            }
                        };
                        self.state.pipe.enqueue(&mut *self.dialect, marker, line);
                    }
                }
                Action::Answer {
                    to,
                    also_answers,
                    text,
                    error,
                    by,
                } => {
                    let started = self.ctx.store.get(&to);
                    let command = started.as_ref().and_then(Message::command);
                    if let Some(command) = command.filter(|_| error.is_none() && by.is_none()) {
                        if let Some(setting) = self.dialect.setting(command, &text) {
                            self.set(setting);
                        }
                        // A command that ends well with nothing to say (claude's `/clear`, `/compact`) is done: the
                        // turn's answer, not a notice, which a waiting sender would take for a failure.
                        if text.trim().is_empty() {
                            respond(
                                &self.ctx,
                                &self.me,
                                &to,
                                format!("{command} done"),
                                false,
                                also_answers,
                            )?;
                            continue;
                        }
                    }
                    if let Some(firing) = started.filter(|m| m.firing.is_some()) {
                        match self.ctx.firings.ended(
                            &firing,
                            &text,
                            error.as_deref(),
                            by.as_ref(),
                            cost,
                        ) {
                            FiringEnd::AsUsual => (),
                            FiringEnd::Nothing => continue,
                        }
                    }
                    // An interrupted turn's text, if any, is cut short: its sender is told who ended it.
                    let notice = by.is_some() || error.is_some() || text.trim().is_empty();
                    let body = match &by {
                        Some(by) => render::interrupted(&self.id, &by.to_string()),
                        None if notice => render::no_answer(&self.id, error.as_deref()),
                        None => text,
                    };
                    respond(&self.ctx, &self.me, &to, body, notice, also_answers)?;
                }
                Action::Drop { id, why } => {
                    // A firing the harness would not take: a failed try of its schedule, told only after the last.
                    if let Some(firing) = self.ctx.store.get(&id).filter(|m| m.firing.is_some()) {
                        self.ctx.firings.ended(&firing, "", Some(&why), None, None);
                        continue;
                    }
                    respond(
                        &self.ctx,
                        &self.me,
                        &id,
                        render::undeliverable(&self.id, &why),
                        true,
                        Vec::new(),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// The batch takes one harness input, receipt and turn, all owned by the starter's marker.
    fn message_line(
        &mut self,
        marker: &str,
        message: &Message,
        how: How,
        intro: bool,
    ) -> io::Result<String> {
        let brief = intro.then(|| self.brief()).flatten();
        let mut text = String::new();
        for fyi in self
            .state
            .tracker
            .fyis(marker)
            .filter_map(|id| self.ctx.store.get(&id))
            .filter(|m| !m.withdrawn)
        {
            text.push_str(&self.render_message(
                &fyi,
                how,
                intro && text.is_empty(),
                brief.as_ref(),
            )?);
            text.push_str("\n\n");
        }
        let batched = !text.is_empty();
        text.push_str(&self.render_message(message, how, intro && !batched, brief.as_ref())?);
        let line = self.dialect.line(marker, &text, how.is_slip());
        if batched
            && self.dialect.write_policy() == WritePolicy::HoldUncertain
            && self.state.pipe.fit_line(line.len()).is_err()
        {
            // A bounded pipe must not let passive FYIs prevent an otherwise deliverable turn.
            self.state.tracker.return_unsent_fyis(marker);
            let text = self.render_message(message, how, intro, brief.as_ref())?;
            Ok(self.dialect.line(marker, &text, how.is_slip()))
        } else {
            Ok(line)
        }
    }

    fn render_message(
        &self,
        message: &Message,
        how: How,
        intro: bool,
        brief: Option<&SeatBrief>,
    ) -> io::Result<String> {
        let firing = message
            .firing
            .as_ref()
            .and_then(|_| self.ctx.firings.now(message));
        let sender_time_zone = match &message.from {
            Address::Person(name) => self
                .ctx
                .daemon
                .upgrade()
                .and_then(|d| d.people().time_zone(name)),
            _ => None,
        };
        let federated = intro
            && self
                .ctx
                .daemon
                .upgrade()
                .is_some_and(|d| d.peers().names(&self.id));
        let view = View {
            me: &self.id,
            atm: &self.ctx.atm.to_string_lossy(),
            time_zone: &TimeZone::system(),
            sender_time_zone: sender_time_zone.as_ref(),
            seat: brief,
            federated,
            firing: firing.as_ref(),
        };
        let about = message
            .reply_to
            .as_ref()
            .and_then(|id| self.ctx.store.get(id));
        let mut unboxed = None;
        let mut files_unavailable = false;
        if !message.files.is_empty() {
            let exposed = if self.record.unboxed {
                crate::attachments::unboxed_body(&self.ctx.paths, message).map(|body| {
                    let mut local = message.clone();
                    local.body = body;
                    unboxed = Some(local);
                })
            } else {
                crate::attachments::expose(&self.ctx.paths, &self.record.id, message)
            };
            if let Err(error) = exposed {
                if !message.fyi {
                    return Err(error);
                }
                files_unavailable = true;
            }
        }
        let message = unboxed.as_ref().unwrap_or(message);
        let mut text = render::shown(message, about.as_ref(), how, intro, &view);
        if files_unavailable {
            text.push_str("\n> [FYI files unavailable]");
        }
        if let Err(error) = crate::images::show(
            &self.ctx.paths,
            &self.record.id,
            self.record.unboxed,
            message,
            &mut text,
        ) {
            if !message.fyi {
                return Err(error);
            }
            // Missing FYI attachments must not stop someone else's turn starting.
            text.push_str("\n> [FYI pictures unavailable]");
        }
        Ok(text)
    }

    /// Why the harness is not given `command`, a person's slash command, if it is not.
    fn cannot_run(&self, command: &str) -> Option<String> {
        let harness = &self.harness;
        match self.dialect.commands() {
            Commands::All => None,
            Commands::Only(these) if these.contains(&command) => None,
            Commands::Only(_) => Some(format!("{harness} can't run {command}")),
            Commands::None => Some(format!("{command} is not supported on {harness} yet")),
        }
    }

    /// A command changed the model or effort for the rest of this run: the record says so, so `atm list` shows it
    /// and a rollover starts with it. The seat's own `seat.toml` stays as it is.
    fn set(&mut self, setting: Setting) {
        match setting {
            Setting::Model(model) => self.record.model = Some(model),
            Setting::Effort(effort) => self.record.effort = Some(effort),
        }
        // Not while the agent is being started, stopped or replaced: that writes or removes the record itself.
        let daemon = self.ctx.daemon.upgrade();
        let claim = daemon.as_ref().map(|d| d.claim(&self.id));
        if matches!(claim, Some(None)) {
            eprintln!(
                "{}: busy, so the record keeps its model and effort",
                self.id
            );
            return;
        }
        let registry = crate::registry::Registry::new(self.ctx.paths.clone());
        let written = match registry.get(&self.record.id) {
            Ok(Some(mut record)) if record.launcher == self.record.launcher => {
                record.model.clone_from(&self.record.model);
                record.effort.clone_from(&self.record.effort);
                registry.put(&record)
            }
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            eprintln!("{}: cannot record the new setting: {error}", self.id);
        }
    }

    /// Stages the intent, queue and failed end; the caller checkpoints them before replacing the process.
    fn stage_park(
        &mut self,
        login: PathBuf,
        model: Option<String>,
        observed: u64,
        reset: Option<u64>,
        report: Option<TurnUsage>,
    ) -> io::Result<()> {
        let facts = Inbox {
            ctx: &self.ctx,
            me: &self.me,
        };
        let pipe = &self.state.pipe;
        self.state
            .tracker
            .rollover(&facts, |marker| pipe.is_unsent(marker));
        self.state.pipe = PipeWriter::default();
        self.state.asking = false;
        self.state.parked = Some(Parked {
            login,
            model,
            observed,
            reset,
            attempted: vec![],
        });
        self.trace.end(
            &self.record,
            Ended::Error {
                why: atm_core::harness::USAGE_LIMIT.into(),
            },
            report,
        )?;
        self.trace.sync(&self.state.tracker, &self.ctx.store);
        Ok(())
    }

    fn parked_tick(&mut self) -> io::Result<bool> {
        let Some(d) = self.ctx.daemon.upgrade() else {
            return Ok(false);
        };
        if self.state.parked.is_none()
            && self.seat.is_some()
            && self.state.tracker.idle()
            && self
                .state
                .tracker
                .untaken()
                .into_iter()
                .any(|id| self.ctx.store.can_wake(&id))
        {
            if let Some(login) = self.login.clone() {
                // Only a login-wide mark parks other running seats. For a model mark this
                // worker keeps using its own session unless the harness refuses its turn.
                let now = now_ms();
                if let Some(until) = d.logins.until(&login, None, now) {
                    self.stage_park(login, None, now, Some(until), None)?;
                    self.checkpoint()?;
                }
            }
        }
        let Some(park) = self.state.parked.as_mut() else {
            return Ok(false);
        };
        d.logins.mark(
            &park.login,
            park.model.as_deref(),
            park.observed,
            park.reset,
        )?;
        if let Some(rx) = &self.replacing {
            match rx.try_recv() {
                Ok(Switch::Busy) => self.replacing = None,
                Ok(Switch::Failed(p)) => {
                    park.attempted.push(p);
                    self.replacing = None
                }
                _ => return Ok(true),
            }
        }
        let candidates = self
            .record
            .grants
            .logins
            .as_deref()
            .unwrap_or(std::slice::from_ref(&park.login))
            .iter()
            .filter(|p| !park.attempted.contains(p));
        let model = park
            .model
            .as_deref()
            .or_else(|| self.dialect.current_model())
            .or(self.record.model.as_deref());
        let Ok(target) = d.logins.choose(candidates, model, now_ms()).cloned() else {
            return Ok(true);
        };
        if target == park.login
            && crate::procid::Held::open(self.record.launcher)?
                .is_some_and(|h| matches!(h.exited(Duration::ZERO), Ok(false)))
        {
            self.state.pipe.open(&self.record.input)?;
            // Parked reloads read no old output. Resume at EOF on the same live launcher.
            self.output = BufReader::new(File::open(&self.record.output)?);
            self.state.offset = self.output.seek(SeekFrom::End(0))?;
            self.state.parked = None;
            return Ok(false);
        }
        let record = self.record.clone();
        let model = model.map(str::to_owned);
        let (tx, rx) = mpsc::channel();
        self.replacing = Some(rx);
        std::thread::spawn(move || {
            let result = match d.claim(&record.id) {
                None => Switch::Busy,
                // Another seat marked it after choose; wait out the mark, not a failed start.
                Some(_claim)
                    if d.logins
                        .until(&target, model.as_deref(), now_ms())
                        .is_some() =>
                {
                    Switch::Busy
                }
                Some(_claim) => match super::rollover::replace(&d, &record, &target) {
                    Ok(()) => Switch::Done,
                    Err(e) => {
                        eprintln!(
                            "{}: rollover to {}: {}",
                            record.id,
                            target.display(),
                            e.message
                        );
                        Switch::Failed(target)
                    }
                },
            };
            let _ = tx.send(result);
        });
        Ok(true)
    }

    fn repair_pending(&mut self) -> io::Result<()> {
        self.adopt_opening();
        let queued = |w: &Self| {
            let opening = w.state.opening.as_deref();
            opening.is_some_and(|marker| w.state.pipe.pending.iter().any(|p| p.marker == marker))
        };
        let opening = queued(self);
        if let Some(event) = self.state.pipe.repair(
            &self.id,
            self.dialect.write_policy(),
            &mut self.state.tracker,
        ) {
            self.track_event(event)?;
        }
        // The repair dropped the opening: all or part of it may have gone out, and like any control it is not
        // replayed. Unless the output already holds its answer there may be no session coming, so it is asked
        // again; a harness that did get the first is then asked twice, which its dialect has to bear.
        if opening && !queued(self) && self.dialect.session().is_some_and(|s| !s.opened()) {
            self.open_session(true);
        }
        Ok(())
    }

    /// The front line's marker, when none of the line is out and it is a firing its schedule no longer wants.
    fn unwanted_front(&self) -> Option<String> {
        let marker = self.state.pipe.unsent_front()?;
        let id = self.state.tracker.written_message(marker)?;
        let firing = self.ctx.store.get(&id).filter(|m| m.firing.is_some())?;
        (!self.ctx.firings.wanted(&firing)).then(|| marker.to_owned())
    }

    fn write_pending(&mut self) -> io::Result<()> {
        if self.state.parked.is_some() {
            return self.checkpoint();
        }
        self.checkpoint()?;
        let policy = self.dialect.write_policy();
        loop {
            // Asked again where a line with none of it written would go out (recovery's writes, and one waiting for
            // room): a firing paused or removed since it was formatted is taken back, and the tracker lets it go.
            // No gate: a pause or rm while the line is being written does not wait for it.
            if let Some(marker) = self.unwanted_front() {
                self.state
                    .pipe
                    .withdraw_unsent(&mut *self.dialect, |p| p.marker == marker);
                self.state.tracker.withdraw_unsent(&marker);
                self.trace.sync(&self.state.tracker, &self.ctx.store);
                continue;
            }
            if let Some((marker, why)) = self.state.pipe.fit_front(&mut *self.dialect) {
                eprintln!("{}: refusing input {marker}: {why}", self.id);
                let id = self.state.tracker.written_message(&marker);
                self.state.tracker.forget(&marker);
                if let Some(id) = id {
                    self.actions(vec![Action::Drop { id, why }])?;
                }
                continue;
            }
            let Some(attempt) = self.state.pipe.prepare_write(policy)? else {
                break;
            };
            if attempt.checkpoint {
                self.checkpoint()?;
            }
            match self.state.pipe.write()? {
                WriteResult::Blocked => break,
                WriteResult::Sent(marker) if policy == WritePolicy::HoldUncertain => {
                    self.track_event(Event::Received { marker })?;
                }
                WriteResult::Sent(_) | WriteResult::Progress => {}
            }
            if attempt.checkpoint {
                self.checkpoint()?;
            }
        }
        self.checkpoint()
    }
}

/// The refusal when `harness` has no way to end a turn but stopping.
pub fn cannot_interrupt(harness: &str, id: &str) -> String {
    format!("{harness} cannot end a turn without ending the agent; {id} was not interrupted")
}

/// Which tool result on its line the step `kind` is, counting it if it is one.
fn nth(kind: &StepKind, results: &mut usize) -> usize {
    let nth = *results;
    if let StepKind::ToolResult { .. } = kind {
        *results += 1;
    }
    nth
}

pub fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// Milliseconds since the Unix epoch; 0 for a clock set before it.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

#[cfg(test)]
mod tests;
