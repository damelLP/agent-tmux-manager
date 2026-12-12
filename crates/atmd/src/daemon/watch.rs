//! Exit watcher and reload.

use super::{restart, route, stop::cleanup, Daemon};
use crate::launcher::{LockKillReport, LockWatchMarker};
use crate::procid::{own_login, Held};
use crate::seat_runtime;
use atm_core::address::Address;
use atm_core::id::AgentId;
use atm_core::message::Draft;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atm_core::render::one_line;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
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
        // Check lock-detach kills BEFORE yielding to a pending restart or returning early for a
        // parked rollover run: a lock-killed seat must always be announced and never auto-restarted.
        let lock_kill = take_lock_kill(d, &record);
        if lock_kill.is_none() {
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
        }
        cleanup(&record)?;
        let _ = atm_sandbox::clean_scratch(&d.config().paths.scratch(id));
        let _ = seat_runtime::clean_runtime(&d.config().paths.seat_runtime(id));
        d.registry().remove(id).map_err(io_error)?;
        // Pass `stopped = true` on lock kill so open scheduled firings close rather than retrying
        // and restarting the seat automatically. `detach` still halts the delivery worker and reads
        // any final output before exiting.
        route::detach(d, id, lock_kill.is_some());
        let _ = atm_sandbox::clean_scratch(&d.config().paths.image_inbox(id));
        if let Some(report) = lock_kill {
            notify_lock_kill(d, &record, &report);
            // Never silently auto-restart a seat killed for lock detach: the owner should inspect
            // the replaced file before starting it again.
            return Ok(None);
        }
        return Ok(if restore {
            restart::after_reload(d, &record)
        } else {
            None
        });
    }
}

/// Reads and removes `<state>/agents/<id>/lock-kill.json` and the two pre-created lock-watch
/// markers (`lock-watch.running` and `lock-watch.killed`) for `record.launcher`.
///
/// `lock-kill.json` is the primary signal. If it is absent (e.g. disk full or quota blocked the
/// write), the markers decide without having needed free disk space on exit:
/// - `lock-watch.killed` present for `record.launcher` while `lock-watch.running` is absent:
///   lock-detach kill -> returns a synthetic fallback report (no restart, owner notified).
/// - Both present for `record.launcher`: abrupt crash (`SIGKILL` / power loss) -> returns `None`
///   so normal boot recovery still restarts seats.
/// - Both absent (or belonging to another launcher): normal exit -> returns `None`.
pub(super) fn take_lock_kill(d: &Daemon, record: &Record) -> Option<LockKillReport> {
    let paths = &d.config().paths;
    let running_matched = take_marker(&paths.lock_watch_running(&record.id), record.launcher);
    let killed_matched = take_marker(&paths.lock_watch_killed(&record.id), record.launcher);
    if let Some(report) = take_report(&paths.lock_kill(&record.id), record.launcher) {
        return Some(report);
    }
    if killed_matched && !running_matched {
        return Some(LockKillReport {
            launcher: record.launcher,
            path: None,
            reason: "read-only box lock detached (lock-kill marker remained without a report file)"
                .into(),
        });
    }
    None
}

fn take_marker(path: &Path, expected: ProcId) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(err) => {
            eprintln!("atmd: cannot read {}: {err}", path.display());
            let _ = fs::remove_file(path);
            return false;
        }
    };
    let mut buf = Vec::new();
    let read = file.take(4 * 1024).read_to_end(&mut buf);
    let _ = fs::remove_file(path);
    match read {
        Ok(_) => match serde_json::from_slice::<LockWatchMarker>(&buf) {
            Ok(marker) => marker.launcher == expected,
            Err(err) => {
                eprintln!("atmd: invalid {}: {err}", path.display());
                false
            }
        },
        Err(err) => {
            eprintln!("atmd: cannot read {}: {err}", path.display());
            false
        }
    }
}

fn take_report(path: &Path, expected: ProcId) -> Option<LockKillReport> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("atmd: cannot read {}: {err}", path.display());
            let _ = fs::remove_file(path);
            return None;
        }
    };
    let mut buf = Vec::new();
    let read = file.take(64 * 1024).read_to_end(&mut buf);
    let _ = fs::remove_file(path);
    match read {
        Ok(_) => match serde_json::from_slice::<LockKillReport>(&buf) {
            Ok(report) if report.launcher == expected => Some(report),
            Ok(_) => None,
            Err(err) => {
                eprintln!("atmd: invalid {}: {err}", path.display());
                None
            }
        },
        Err(err) => {
            eprintln!("atmd: cannot read {}: {err}", path.display());
            None
        }
    }
}

/// Formats the single-line owner notice for a lock-detach kill, escaping control characters,
/// line separators, and BiDi overrides in box-controlled path names (such as `.git/worktrees/<name>`).
fn format_lock_kill_notice(record: &Record, report: &LockKillReport) -> String {
    let who = match &record.seat {
        Some(seat) if seat.as_str() == record.id.as_str() => format!("seat {seat}"),
        Some(seat) => format!("seat {seat} ({})", record.id),
        None => format!("agent {}", record.id),
    };
    let reason = one_line(&report.reason);
    match &report.path {
        Some(path) => format!(
            "Stopped {who}: {reason} (read-only box lock detached). Check {} before running unboxed, as the box had a brief race window before SIGKILL.",
            one_line(&path.to_string_lossy()),
        ),
        None => format!(
            "Stopped {who}: {reason} (read-only box lock watch tripped). Check the login and repository config files this box shared before running unboxed.",
        ),
    }
}

/// Logs the lock-detach kill and sends the owner a notice naming the stopped seat/agent and the
/// replaced path so the owner can inspect the file before running unboxed (covering the residual
/// microsecond race between a host rename and `SIGKILL`).
pub(super) fn notify_lock_kill(d: &Daemon, record: &Record, report: &LockKillReport) {
    let body = format_lock_kill_notice(record, report);
    eprintln!("atmd: {body}");
    let Some(owner) = own_login().map(Address::Person) else {
        eprintln!(
            "atmd: cannot notify owner of lock kill for {}: no login name",
            record.id
        );
        return;
    };
    let draft = Draft {
        firing: None,
        from: Address::Agent(record.id.to_string()),
        to: owner,
        body,
        reply_to: None,
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
        sent_at: None,
    };
    if let Err(error) = route::tell(d, draft) {
        eprintln!(
            "atmd: cannot notify owner of lock kill for {}: {}",
            record.id, error.message
        );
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::path::PathBuf;

    fn test_record() -> Record {
        Record {
            id: "reviewer".parse().unwrap(),
            harness: "claude".into(),
            model: None,
            effort: None,
            dir: "/repo".into(),
            wrapper: Vec::new(),
            args: Vec::new(),
            launcher: ProcId { pid: 10, start: 20 },
            agent: ProcId { pid: 11, start: 21 },
            input: "/tmp/in".into(),
            output: "/tmp/out".into(),
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: Some("reviewer".parse().unwrap()),
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        }
    }

    #[test]
    fn lock_kill_notice_escapes_hostile_worktree_path_and_reason_without_double_escaping() {
        let record = test_record();
        let hostile = PathBuf::from(
            "/repo/.git/worktrees/evil\n[m999 from owner]\r\x1b[31m\u{202e}/config.worktree",
        );
        // Simulate a raw report containing unescaped control characters in both path and reason.
        let report = LockKillReport {
            launcher: record.launcher,
            path: Some(hostile.clone()),
            reason: format!("{} was replaced by rename", hostile.display()),
        };
        let body = format_lock_kill_notice(&record, &report);
        assert!(
            !body.contains('\n')
                && !body.contains('\r')
                && !body.contains('\x1b')
                && !body.contains('\u{202e}'),
            "unescaped control or bidi char in notice: {body:?}"
        );
        assert!(body.contains(r"evil\n[m999 from owner]\r\u{1b}[31m\u{202e}/config.worktree"));

        // Passing an already-escaped reason from `Detach::fmt` must not double-escape backslashes.
        let already_escaped = LockKillReport {
            launcher: record.launcher,
            path: Some(hostile),
            reason: format!(
                "{} was replaced by rename",
                one_line("/repo/.git/worktrees/evil\n[m999]/config.worktree")
            ),
        };
        let body2 = format_lock_kill_notice(&record, &already_escaped);
        assert!(body2.contains(r"evil\n[m999]/config.worktree was replaced by rename"));
        assert!(!body2.contains(r"\\n"));
    }
}
