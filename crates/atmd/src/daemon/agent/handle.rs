//! The daemon's handle to one worker and its live status.
use super::{now_ms, Ctx, Interrupting, Live, Note, Worker};
use crate::{store::Store, turns::Trace};
use atm_core::{
    address::Address, harness::Dialect, id::MessageId, message::Message, procid::ProcId,
    registry::Record,
};
use atm_protocol::{code, Ended, WireError};
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, PoisonError,
    },
    thread::{self, JoinHandle},
};

/// The daemon's hold on one agent's thread.
pub struct Handle {
    endpoint: AgentRun,
    thread: JoinHandle<()>,
}

impl std::ops::Deref for Handle {
    type Target = AgentRun;
    fn deref(&self) -> &AgentRun {
        &self.endpoint
    }
}

/// An endpoint bound to one generation, usable after releasing the router's map lock.
#[derive(Clone)]
pub struct AgentRun {
    notes: mpsc::Sender<Note>,
    live: Arc<Mutex<Live>>,
    /// The run this handle follows: its record's launcher.
    run: ProcId,
    /// That run's output file, opened when the handle was made: a later run's output is a new file at the same
    /// path, and this one is renamed. `None` if it could not be opened.
    output: Option<Arc<File>>,
    restarting: Arc<AtomicBool>,
}

impl AgentRun {
    pub fn live(&self) -> &Arc<Mutex<Live>> {
        &self.live
    }

    pub fn run(&self) -> ProcId {
        self.run
    }

    pub fn output(&self) -> Option<&Arc<File>> {
        self.output.as_ref()
    }

    /// Asks the thread to end the open turn for `by`; the answer comes on the channel, which is not waited on
    /// past `gives_up`. `None`: the thread has ended.
    pub fn interrupt(
        &self,
        by: Address,
        hold_until: Option<u64>,
        gives_up: u64,
    ) -> Option<mpsc::Receiver<Interrupting>> {
        let (reply, answer) = mpsc::channel();
        self.notes
            .send(Note::Interrupt {
                by,
                hold_until,
                gives_up,
                reply,
            })
            .ok()?;
        Some(answer)
    }

    /// The thread has ended: the agent stopped, or its delivery did.
    pub fn gone(&self) -> bool {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .gone
    }

    /// Message `id` waits on something else: a turn, a hold after an interrupt, or another message not yet taken
    /// (a line on its way in that will start a turn, or one that goes first). FYIs cannot hold it up.
    pub fn busy_for(&self, id: &MessageId, store: &Store) -> bool {
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.trace.open().is_some()
            || live.hold.is_some()
            || live.untaken.iter().any(|u| u != id && store.can_wake(u))
    }

    /// A firing the agent has been given and has not yet answered: its turn is the firing's.
    pub fn firing(&self) -> Option<MessageId> {
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.firing
    }

    /// After process exit the output is final. Consume it before the watcher decides
    /// whether this generation exited normally or left a limit transition to complete.
    /// True if a pending explicit restart will clean up this generation instead.
    pub(in crate::daemon) fn drain_output(&self) -> bool {
        let (done, rx) = mpsc::channel();
        self.notes.send(Note::DrainOutput(done)).is_ok() && rx.recv().unwrap_or(false)
    }

    /// Reserve this generation and ask for its next turn boundary, not an interrupt.
    pub(in crate::daemon) fn prepare_restart(
        &self,
        id: &str,
        ready: mpsc::Sender<()>,
    ) -> Result<(), WireError> {
        if self.restarting.swap(true, Ordering::AcqRel) {
            return Err(WireError::new(
                code::CONFLICT,
                format!("{id} is already waiting to restart"),
            ));
        }
        self.notes.send(Note::Restart(ready)).map_err(|_| {
            self.restarting.store(false, Ordering::Release);
            crate::daemon::refused(format!("{id} has no running delivery worker"))
        })
    }

    pub(in crate::daemon) fn restart_pending(&self) -> bool {
        self.restarting.load(Ordering::Acquire)
    }

    /// Release the reservation. If the coordinator left this run alive, resume its delivery.
    pub(in crate::daemon) fn finish_restart(&self) {
        let _ = self.notes.send(Note::CancelRestart);
        self.restarting.store(false, Ordering::Release);
    }

    /// False: the thread has ended.
    pub fn offer(&self, m: &Message) -> bool {
        self.notes.send(Note::Offer(m.clone())).is_ok()
    }

    /// The worker checks and replaces the message before any further writes to this run.
    pub(in crate::daemon) fn edit(
        &self,
        edit: super::super::route::Edit,
    ) -> Option<mpsc::Receiver<Result<Message, atm_protocol::WireError>>> {
        let (reply, answer) = mpsc::channel();
        self.notes.send(Note::Edit { edit, reply }).ok()?;
        Some(answer)
    }

    /// Hands on a firing, whenever it was stored (`Tracker::offer_firing`). False: the thread has ended.
    pub fn offer_firing(&self, m: &Message) -> bool {
        self.notes.send(Note::Firing(m.clone())).is_ok()
    }

    pub fn skip(&self, number: u64) {
        let _ = self.notes.send(Note::Skip(number));
    }

    /// Takes back a `skip`: the waiting command the message was handed to has gone, so it is for the agent's
    /// input after all. False: the thread has ended.
    pub fn restore(&self, m: &Message) -> bool {
        self.notes.send(Note::Restore(m.clone())).is_ok()
    }

    /// False: the thread has ended.
    pub fn quiet(&self, until: Option<u64>) -> bool {
        self.notes.send(Note::Quiet(until)).is_ok()
    }
}

impl Handle {
    pub(in crate::daemon) fn endpoint(&self) -> &AgentRun {
        &self.endpoint
    }

    pub fn halt(self) {
        self.halt_worker(false);
    }

    pub(super) fn halt_worker(self, end_turn: bool) {
        let _ = self.notes.send(Note::Halt { end_turn });
        let _ = self.thread.join();
    }
}

pub fn spawn(ctx: Ctx, record: &Record, dialect: Box<dyn Dialect>, fresh: bool) -> Handle {
    spawn_after(ctx, record, dialect, fresh, None)
}

/// Publish the new channel under the routing gate. Before reading the checkpoint, wait outside
/// the gate for all notes sent to the predecessor to be applied and saved.
pub(in crate::daemon) fn spawn_after(
    ctx: Ctx,
    record: &Record,
    dialect: Box<dyn Dialect>,
    fresh: bool,
    old: Option<Handle>,
) -> Handle {
    let (notes, rx) = mpsc::channel();
    let id = record.id.clone();
    let live = Arc::new(Mutex::new(Live {
        trace: Trace::default(),
        hold: None,
        interrupt: dialect.interrupter().is_some(),
        context: None,
        untaken: Vec::new(),
        gone: false,
        firing: None,
        origin: super::TurnOrigin::Unknown,
        last_remote_turn: None,
    }));
    let changed = Arc::clone(&ctx.changed);
    // Establish the start cursor before anyone can append a message for this handle.
    let r = record.clone();
    let status = Arc::clone(&live);
    let open = move || Worker::open(ctx, &r, dialect, fresh, status);
    let shown = Arc::clone(&live);
    let run = move |opened: std::io::Result<(Worker, bool)>| {
        if let Err(error) = opened.and_then(|(mut worker, resumed)| worker.run(rx, resumed)) {
            eprintln!("{id}: delivery stopped: {error}");
        }
        let mut live = shown.lock().unwrap_or_else(PoisonError::into_inner);
        live.trace.end(now_ms(), Ended::Stopped, None);
        live.gone = true;
        drop(live);
        changed.bump();
    };
    let thread = match old {
        // Ordinary fresh starts still establish their high-water mark before the gate opens.
        None => {
            let opened = open();
            thread::spawn(move || run(opened))
        }
        Some(old) => thread::spawn(move || {
            old.halt();
            run(open());
        }),
    };
    Handle {
        thread,
        endpoint: AgentRun {
            notes,
            live,
            run: record.launcher,
            output: File::open(&record.output).ok().map(Arc::new),
            restarting: Arc::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::message::Draft;

    #[test]
    fn passive_messages_do_not_make_an_idle_handle_busy_for_a_firing() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path()).unwrap();
        let send = |fyi| {
            store
                .append(Draft {
                    from: Address::Person("sender".into()),
                    to: Address::Agent("receiver".into()),
                    body: "context".into(),
                    reply_to: None,
                    blocker: false,
                    fyi,
                    notice: false,
                    final_text: false,
                    firing: None,
                    sent_at: None,
                })
                .unwrap()
                .id
        };
        let fyi = send(true);
        let firing = send(false);
        let (notes, _received) = mpsc::channel();
        let run = AgentRun {
            notes,
            live: Arc::new(Mutex::new(Live {
                trace: Trace::default(),
                hold: None,
                interrupt: false,
                context: None,
                untaken: vec![fyi, firing],
                gone: false,
                firing: None,
                origin: super::super::TurnOrigin::Unknown,
                last_remote_turn: None,
            })),
            run: ProcId { pid: 1, start: 2 },
            output: None,
            restarting: Arc::default(),
        };
        assert!(!run.busy_for(&firing, &store));
        run.live.lock().unwrap().untaken.push(send(false));
        assert!(run.busy_for(&firing, &store));
    }
}
