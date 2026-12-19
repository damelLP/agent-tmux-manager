//! Stop and cleanup. The order of the steps is what keeps both promises: nothing of the agent's is left
//! running, and no process that is not the agent's is ever signalled.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{agent, health, route, watch, Caller, Daemon};
use crate::procid::{kill_session, Held, Sweep};
use crate::seat_runtime;
use atm_core::limits::{CLEANUP_WAIT, LAUNCHER_WAIT};
use atm_core::registry::Record;
use atm_protocol::{code, StopParams, StopResult, WireError};

/// Stops the agent `p.id` and removes its entry.
pub fn stop(d: &Arc<Daemon>, caller: &Caller, p: StopParams) -> Result<StopResult, WireError> {
    let id: atm_core::id::AgentId =
        p.id.parse()
            .map_err(|_| WireError::new(code::NOT_FOUND, format!("no agent '{}'", p.id)))?;
    // Let boot recovery remove the stale record or replace it before we claim the name.
    d.boot_recovery.wait(&id);
    let busy = || WireError::new(code::CONFLICT, format!("{id} is busy"));
    let _claim = d.claim(&id).ok_or_else(busy)?;
    let record = d
        .registry()
        .get(&id)
        .map_err(|err| stop_error(&id, err))?
        .ok_or_else(|| super::not_found(format!("no agent '{id}'")))?;
    caller.authorize_stop(d, &record)?;
    let outcome = stop_claimed(d, &record)?;
    let schedules = d.schedules().stop_line(&id);
    Ok(StopResult {
        id: id.to_string(),
        was_running: outcome.was_running,
        schedules,
    })
}

pub(super) struct StopOutcome {
    pub was_running: bool,
    pub lock_killed: bool,
}

fn stop_error(id: &str, why: impl std::fmt::Display) -> WireError {
    WireError::new(code::INTERNAL, format!("could not stop {id}: {why}"))
}

/// Stops this recorded generation with its name already claimed.
pub(super) fn stop_claimed(d: &Arc<Daemon>, record: &Record) -> Result<StopOutcome, WireError> {
    let id = &record.id;
    crate::launcher::Ticket::revoke(&d.config().paths.agent(id), record.launcher)
        .map_err(|e| stop_error(id, e))?;
    let observed = agent::now_ms();
    let ended = terminate(record).map_err(|e| stop_error(id, e))?;
    // Peek before registry removal so a failure there keeps the report and markers intact.
    let lock_kill = watch::peek_lock_kill(d, record);
    // A stop may claim an already-dead generation before its watcher does. It is still
    // an unexpected exit, even if termination cleaned up live descendants of that run.
    let unexpected_exit = !ended.launcher_was_live
        && lock_kill.is_none()
        && record.seat.is_some()
        && agent::parked(&d.config().paths.delivery(id), record.launcher)
            .inspect_err(|error| eprintln!("atmd: cannot check whether {id} was parked: {error}"))
            .is_ok_and(|parked| !parked);
    // Clean scratch and seat-runtime before removing the entry; clear_lock_kill_files removes any
    // remaining empty agents/<id> folder afterwards while leaving outputs and seat folders intact.
    let _ = atm_sandbox::clean_scratch(&d.config().paths.scratch(id));
    let _ = seat_runtime::clean_runtime(&d.config().paths.seat_runtime(id));
    d.registry().remove(id).map_err(|err| stop_error(id, err))?;
    route::detach(d, id, true);
    let _ = atm_sandbox::clean_scratch(&d.config().paths.image_inbox(id));
    let lock_killed = if let Some(report) = lock_kill {
        watch::notify_lock_kill(d, record, &report);
        true
    } else {
        if unexpected_exit {
            health::record_stop(d, record.seat.as_ref(), observed);
        }
        false
    };
    watch::clear_lock_kill_files(d, id);
    Ok(StopOutcome {
        was_running: ended.was_running,
        lock_killed,
    })
}

pub(super) struct Terminated {
    was_running: bool,
    launcher_was_live: bool,
}

/// Stop just the recorded process generation. Delivery and schedule obligations are not process resources.
pub(super) fn terminate(record: &Record) -> Result<Terminated, String> {
    let launcher = Held::open(record.launcher).map_err(|e| e.to_string())?;
    let mut launcher_was_live = false;
    if let Some(held) = &launcher {
        launcher_was_live = !held.exited(Duration::ZERO).map_err(|e| e.to_string())?;
        if launcher_was_live {
            held.signal(libc::SIGTERM)
                .and_then(|()| held.exited(LAUNCHER_WAIT))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(Terminated {
        was_running: cleanup(record)? || launcher_was_live,
        launcher_was_live,
    })
}

/// Kills what is left of an agent whose launcher did not clean up: the launcher's session, then the agent if
/// it is anywhere else. `Ok(true)` if anything was signalled. Only a process verified by pid and start time is
/// signalled; members of the session that cannot be proven ours are left alone, with a line on stderr.
pub fn cleanup(record: &Record) -> Result<bool, String> {
    let sid = record.launcher.pid;
    let limit = Instant::now() + CLEANUP_WAIT;
    let (mut signalled, mut swept) = (false, false);
    loop {
        // The session first: the agent may be the only proof that its members are ours.
        let sweep = kill_session(record.launcher, record.agent);
        let agent = Held::open(record.agent).and_then(|held| match held {
            Some(held) => held.signal(libc::SIGKILL).map(|()| true),
            None => Ok(false),
        });
        // Unverified members are final unless we signalled members ourselves: those may still be exiting.
        let late = Instant::now() >= limit;
        let unverified = matches!(sweep, Ok(Sweep::CannotVerify));
        swept |= matches!(sweep, Ok(Sweep::Signalled(1..)));
        signalled |= swept || matches!(agent, Ok(true));
        let left = match (&sweep, &agent) {
            (_, Ok(true)) => Some(format!("pid {} is still running", record.agent.pid)),
            (_, Err(err)) => Some(format!("cannot signal pid {}: {err}", record.agent.pid)),
            (Err(err), _) => Some(format!("cannot sweep session {sid}: {err}")),
            (Ok(Sweep::Signalled(1..)), _) => Some(format!("session {sid} is still running")),
            (Ok(Sweep::CannotVerify), _) if swept && !late => Some(String::new()),
            (Ok(_), Ok(false)) => None,
        };
        match left {
            None => {
                if unverified {
                    let id = &record.id;
                    eprintln!("atmd: {id}: leftover processes in session {sid} cannot be verified as this agent's; left alone");
                }
                return Ok(signalled);
            }
            Some(why) if late => return Err(why),
            Some(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procid::{stat, Held, ProcIdExt};
    use atm_core::procid::ProcId;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// A test-owned session: its leader, and the `sleep 30`s the leader started. All killed on drop.
    struct Session {
        child: Child,
        leader: ProcId,
        sleeps: Vec<ProcId>,
    }

    impl Session {
        /// `script` runs under `setsid sh -c` and prints one pid for each `sleep` it starts.
        fn new(script: &str, sleeps: usize) -> Session {
            let mut child = Command::new("setsid")
                .args(["sh", "-c", script])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let sleeps = (0..sleeps)
                .map(|_| ProcId::of(lines.next().unwrap().unwrap().parse().unwrap()).unwrap())
                .collect();
            let leader = ProcId {
                pid: child.id(),
                start: stat(child.id()).unwrap().start,
            };
            Session {
                child,
                leader,
                sleeps,
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            for id in self.sleeps.iter().chain([&self.leader]) {
                if let Ok(Some(held)) = Held::open(*id) {
                    let _ = held.signal(libc::SIGKILL);
                }
            }
            let _ = self.child.wait();
        }
    }

    fn record(launcher: ProcId, agent: ProcId) -> Record {
        Record {
            id: "x".parse().unwrap(),
            harness: "claude".to_owned(),
            model: None,
            effort: None,
            dir: "/".into(),
            wrapper: Vec::new(),
            args: Vec::new(),
            launcher,
            agent,
            input: "/nonexistent/in".into(),
            output: "/nonexistent/out".into(),
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: None,
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        }
    }

    fn gone(id: ProcId) -> bool {
        ProcId::of(id.pid) != Some(id)
    }

    fn until_gone(id: ProcId) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !gone(id) {
            assert!(Instant::now() < deadline, "pid {} is still running", id.pid);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cleanup_sweeps_the_session_while_the_launcher_lives() {
        let session = Session::new("sleep 30 & echo $!; sleep 30 & echo $!; wait", 2);
        let (agent, other) = (session.sleeps[0], session.sleeps[1]);
        assert_eq!(cleanup(&record(session.leader, agent)), Ok(true));
        assert!(gone(session.leader) && gone(agent) && gone(other));
    }

    #[test]
    fn cleanup_sweeps_the_session_while_only_the_agent_lives() {
        let mut session = Session::new("sleep 30 & echo $!; sleep 30 & echo $!", 2);
        let (agent, other) = (session.sleeps[0], session.sleeps[1]);
        session.child.wait().unwrap();
        assert_eq!(cleanup(&record(session.leader, agent)), Ok(true));
        assert!(gone(agent) && gone(other));
    }

    #[test]
    fn cleanup_leaves_unverified_leftovers_alone() {
        let mut session = Session::new("sleep 30 & echo $!; sleep 30 & echo $!", 2);
        let (agent, other) = (session.sleeps[0], session.sleeps[1]);
        session.child.wait().unwrap();
        Held::open(agent)
            .unwrap()
            .unwrap()
            .signal(libc::SIGKILL)
            .unwrap();
        until_gone(agent);
        let asked = Instant::now();
        assert_eq!(cleanup(&record(session.leader, agent)), Ok(false));
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "nothing was signalled, so nothing to wait for"
        );
        assert_eq!(ProcId::of(other.pid), Some(other));
    }

    #[test]
    fn cleanup_kills_a_verified_agent_outside_the_session() {
        let mut session = Session::new("sleep 30 & echo $!", 1);
        session.child.wait().unwrap();
        let mut elsewhere = Command::new("sleep").arg("30").spawn().unwrap();
        let agent = ProcId::of(elsewhere.id()).unwrap();
        let result = cleanup(&record(session.leader, agent));
        let killed = elsewhere.wait().unwrap();
        assert_eq!(result, Ok(true));
        assert!(!killed.success());
        assert_eq!(ProcId::of(session.sleeps[0].pid), Some(session.sleeps[0]));
    }

    #[test]
    fn cleanup_spares_a_pid_with_another_start_time() {
        let session = Session::new("sleep 30 & echo $!; wait", 1);
        let stale = |id: ProcId| ProcId {
            pid: id.pid,
            start: id.start + 1,
        };
        assert_eq!(
            cleanup(&record(stale(session.leader), stale(session.sleeps[0]))),
            Ok(false)
        );
        assert!(!gone(session.leader) && !gone(session.sleeps[0]));
    }
}
