//! Exit watcher and reload.

use super::{restart, route, stop::cleanup, Daemon};
use crate::procid::Held;
use crate::seat_runtime;
use atm_core::id::AgentId;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use std::io;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

pub fn watch(d: &Arc<Daemon>, record: &Record) {
    watch_launcher(d, record, Held::open(record.launcher));
}

fn watch_launcher(d: &Arc<Daemon>, record: &Record, held: io::Result<Option<Held>>) {
    let d = Arc::clone(d);
    let id = record.id.clone();
    let launcher = record.launcher;
    if let Err(error) = thread::Builder::new().spawn(move || {
        let result = wait_for_exit(held)
            .map_err(|error| error.to_string())
            .and_then(|()| clean_exit(&d, &id, launcher, false));
        if let Err(error) = result {
            eprintln!("atmd: watch {id}: {error}");
        }
    }) {
        eprintln!("atmd: watch {}: {error}", record.id);
    }
}

fn wait_for_exit(held: io::Result<Option<Held>>) -> io::Result<()> {
    if let Some(held) = held? {
        while !held.exited(Duration::from_secs(3600))? {}
    }
    Ok(())
}

fn clean_exit(
    d: &Arc<Daemon>,
    id: &AgentId,
    launcher: ProcId,
    restore: bool,
) -> Result<Option<restart::BootFailure>, String> {
    let io_error = |error: io::Error| error.to_string();
    let poll = Duration::from_millis(100);
    loop {
        let Some(claim) = d.claim(id) else {
            thread::sleep(poll);
            continue;
        };
        // A stop/start may have replaced the record while we waited for the launcher or the claim.
        let Some(record) = d
            .registry()
            .get(id)
            .map_err(io_error)?
            .filter(|r| r.launcher == launcher)
        else {
            return Ok(None);
        };
        let restarting = d.router().agent(id.as_str()).filter(|run| {
            record.seat.is_some()
                && run.run() == launcher
                && run.drain_output()
                && run.restart_pending()
        });
        if let Some(run) = restarting {
            // Give the restart the first chance at cleanup, but check again if it left this record alone.
            drop(claim);
            while run.restart_pending() {
                thread::sleep(poll);
            }
            continue;
        }
        if super::agent::parked(&d.config().paths.delivery(id), launcher).map_err(io_error)? {
            return Ok(None);
        }
        cleanup(&record)?;
        let _ = atm_sandbox::clean_scratch(&d.config().paths.scratch(id));
        let _ = seat_runtime::clean_runtime(&d.config().paths.seat_runtime(id));
        d.registry().remove(id).map_err(io_error)?;
        route::detach(d, id, false);
        let _ = atm_sandbox::clean_scratch(&d.config().paths.image_inbox(id));
        return Ok(if restore {
            restart::after_reload(d, &record)
        } else {
            None
        });
    }
}

/// Boot recovery runs separately. A waiter may warn once without interrupting the work.
pub(super) struct Recovery {
    finished: mpsc::Receiver<()>,
    worker: thread::JoinHandle<()>,
}

impl Recovery {
    pub(super) fn start(work: impl FnOnce() + Send + 'static) -> io::Result<Self> {
        let (done, finished) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("boot-recovery".into())
            .spawn(move || {
                work();
                let _ = done.send(());
            })?;
        Ok(Self { finished, worker })
    }

    pub(super) fn join(self, warn_after: Duration, warn: impl FnOnce()) -> thread::Result<()> {
        if self.finished.recv_timeout(warn_after) == Err(mpsc::RecvTimeoutError::Timeout) {
            warn();
        }
        self.worker.join()
    }
}

/// Restore live delivery immediately, and return the separate boot-recovery work for the peer door.
pub(super) fn reload(d: &Arc<Daemon>) -> Option<Recovery> {
    let mut dead = Vec::new();
    for entry in d.registry().all() {
        match entry {
            Ok(record) => {
                let held = Held::open(record.launcher);
                if let Err(e) = crate::launcher::Ticket::revoke(
                    &d.config().paths.agent(&record.id),
                    record.launcher,
                ) {
                    eprintln!("atmd: cannot reconcile replacement for {}: {e}", record.id);
                    continue;
                }
                // The thread first, so the watcher finds it there if the agent has already gone.
                route::attach(d, &record, false);
                // Only absence observed by reload qualifies, not a later exit or a pidfd error.
                match held {
                    Ok(None) => dead.push((record.id, record.launcher)),
                    held => watch_launcher(d, &record, held),
                }
            }
            Err((path, error)) => {
                eprintln!("atmd: skipping unreadable {}: {error}", path.display())
            }
        }
    }
    if dead.is_empty() {
        return None;
    }
    let d = Arc::clone(d);
    match Recovery::start(move || restore_dead(&d, dead)) {
        Ok(recovery) => Some(recovery),
        Err(error) => {
            eprintln!("atmd: cannot start boot recovery: {error}");
            None
        }
    }
}

fn restore_dead(d: &Arc<Daemon>, dead: Vec<(AgentId, ProcId)>) {
    let mut failures = Vec::new();
    for (id, launcher) in dead {
        match clean_exit(d, &id, launcher, true) {
            Ok(Some(failure)) => failures.push(failure),
            Ok(None) => (),
            Err(error) => eprintln!("atmd: watch {id}: {error}"),
        }
    }
    // A worker can fail before its lead's turn to start. Deliver only after all starts are done.
    restart::report_boot_failures(d, failures);
}
