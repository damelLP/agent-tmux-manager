//! The child of atmd stays as a session leader and subreaper until the whole bridge tree is gone.
//! Only this process is recorded and signalled by atmd. It holds the tree even across an atmd crash.

use super::process::STOP_GRACE;
use crate::procid;
use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub fn child(argv: impl IntoIterator<Item = OsString>) -> io::Result<()> {
    let mut argv = argv.into_iter();
    let command = argv
        .next()
        .ok_or_else(|| io::Error::other("missing channel command"))?;
    if !Path::new(&command).is_absolute() {
        return Err(io::Error::other("channel command must be absolute"));
    }
    let signals = enter_session()?;
    let mut bridge = Command::new(&command);
    // Stay in the keeper's session, but a bridge signalling its own group cannot kill the keeper.
    bridge.args(argv).stdin(Stdio::null()).process_group(0);
    // SAFETY: this single-threaded subprocess calls only async-signal-safe functions after fork.
    unsafe { bridge.pre_exec(move || mask(libc::SIG_UNBLOCK, &signals)) };
    // `wait_tree` reaps this child and any adopted ones instead of using `Child::wait`.
    let pid = bridge
        .spawn()
        .map_err(|error| io::Error::other(format!("{}: {error}", Path::new(&command).display())))?
        .id() as libc::pid_t;
    wait_tree(&signals, pid);
    Ok(())
}

fn enter_session() -> io::Result<libc::sigset_t> {
    // SAFETY: setsid takes no arguments; prctl uses only integer arguments here. The calls do not
    // touch Rust memory. Only this single-threaded helper sets its signal dispositions/mask.
    unsafe {
        if libc::setsid() < 0 || libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGCHLD] {
            libc::sigaddset(&mut signals, signal);
        }
        mask(libc::SIG_BLOCK, &signals)?;
        // In particular, inherited SIG_IGN on SIGCHLD would auto-reap children behind our back.
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGCHLD] {
            if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(signals)
    }
}

fn mask(how: libc::c_int, signals: &libc::sigset_t) -> io::Result<()> {
    // SAFETY: `signals` is initialized, and we do not ask for the old mask.
    if unsafe { libc::sigprocmask(how, signals, std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn wait_tree(signals: &libc::sigset_t, bridge: libc::pid_t) {
    let me = process::id();
    let mut bridge_alive = true;
    let mut deadline = None;
    while reap(bridge, &mut bridge_alive) {
        match deadline {
            Some(deadline) if Instant::now() >= deadline => break,
            None if !bridge_alive => break,
            _ => (),
        }
        match next_signal(signals, deadline) {
            Some(libc::SIGTERM | libc::SIGINT) if deadline.is_none() => {
                // Signal every process group below us, even children that moved to their own session.
                procid::signal_tree(me, libc::SIGTERM);
                deadline = Some(Instant::now() + STOP_GRACE);
            }
            Some(_) => (),
            None => break,
        }
    }
    // Keep the session leader alive until all descendants have gone. In particular, don't SIGKILL
    // the leader along with the group: a late fork could outlive it and escape recovery. Orphans are
    // adopted by this subreaper, so ECHILD proves the whole tree has drained, not just one group.
    while reap(bridge, &mut bridge_alive) {
        procid::kill_tree(me);
        thread::sleep(Duration::from_millis(20));
    }
}

fn next_signal(signals: &libc::sigset_t, deadline: Option<Instant>) -> Option<i32> {
    loop {
        // SAFETY: initialized signal set and optional live timespec, with a null siginfo as allowed.
        let signal = unsafe {
            if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                let timeout = libc::timespec {
                    tv_sec: left.as_secs() as libc::time_t,
                    tv_nsec: left.subsec_nanos() as libc::c_long,
                };
                libc::sigtimedwait(signals, std::ptr::null_mut(), &timeout)
            } else {
                libc::sigwaitinfo(signals, std::ptr::null_mut())
            }
        };
        if signal > 0 {
            return Some(signal);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Reap terminated children and return whether any are left. Only ECHILD lets the keeper go.
fn reap(bridge: libc::pid_t, bridge_alive: &mut bool) -> bool {
    loop {
        // SAFETY: waitpid takes a null status pointer when the caller does not need the status.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            0 => return true,
            pid if pid > 0 => *bridge_alive &= pid != bridge,
            _ => match io::Error::last_os_error().raw_os_error() {
                Some(libc::ECHILD) => return false,
                Some(libc::EINTR) => (),
                _ => return true,
            },
        }
    }
}
