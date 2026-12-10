//! Who is calling: an agent when a launcher of the registry is above the caller, else the login that owns it.
//! Nothing the caller says is used: the kernel names the process, and `/proc` names its parents.
//!
//! Whatever cannot be read is a refusal, never a person. So is a caller in a bwrap box with no launcher of the
//! registry above it: another daemon's schedule check box has none, and may still reach this daemon's socket.
//!
//! One known limit: if a launcher is killed outright, a process of that agent that had moved to its own session
//! can survive, and with the record gone it is taken for a person (first plan, assumption 8; the sandbox design
//! closes it).

use super::{refused, Caller};
use crate::procid::{self, AcceptedAt, Held};
use crate::registry::Registry;

use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atm_protocol::WireError;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// How many parents the walk reads before it gives up.
const STEPS: usize = 64;

/// The file name of the launcher binary, as `atmd` runs it.
const LAUNCHER: &str = "atm-launcher";

/// The file name (and process name) of bubblewrap, the box of agents and schedule checks. Detection assumes the
/// box binary is named this: `ATM_CORE_BWRAP` (a test knob) must name a file called `bwrap` for it to hold.
const BWRAP: &str = "bwrap";

/// Records keyed by verified launcher identity.
type Launchers = HashMap<(u32, u64), Record>;

/// Where the walk up from a caller ended.
enum Above {
    /// At the first recorded launcher: this agent.
    Agent(Box<Record>),
    /// At the top, with no recorded launcher. Each bwrap passed on the way.
    Top(Vec<ProcId>),
}

/// The identity mode, probed once when the listener starts.
pub struct Identity {
    weaker: bool,
}

/// The weak hold (or refusal) taken at accept. The strong hold is deferred until the request arrives.
pub struct Accepted(Option<Result<(u32, Held), WireError>>);

impl Identity {
    pub fn probe() -> Self {
        let weaker = procid::lacks_peer_pidfd();
        if weaker {
            eprintln!(
                "atmd: kernel lacks SO_PEERPIDFD; using weaker caller identity (SO_PEERCRED)"
            );
        }
        Self { weaker }
    }

    pub fn accepted(&self, stream: &UnixStream) -> Accepted {
        Accepted(self.weaker.then(|| {
            let accepted = AcceptedAt::now();
            checked_peer(stream, |pid| Held::connected_by_pid(pid, accepted.ticks()?))
        }))
    }
}

fn checked_peer(
    stream: &UnixStream,
    hold: impl FnOnce(u32) -> io::Result<Option<Held>>,
) -> Result<(u32, Held), WireError> {
    let peer = procid::peer(stream).map_err(|_| unknown())?;
    require_owner(peer.uid)?;
    let held = hold(peer.pid).ok().flatten().ok_or_else(unknown)?;
    Ok((peer.uid, held))
}

pub fn caller(
    registry: &Registry,
    stream: &UnixStream,
    accepted: &Accepted,
) -> Result<Caller, WireError> {
    let strong;
    let (uid, held) = if let Some(weak) = &accepted.0 {
        weak.as_ref().map_err(Clone::clone)?
    } else {
        strong = checked_peer(stream, |_| Held::connected(stream))?;
        &strong
    };
    let uid = *uid;
    let mut launchers = Launchers::new();
    let mut unreadable = None;
    for record in registry.all() {
        match record {
            Ok(record) => {
                launchers.insert((record.launcher.pid, record.launcher.start), record);
            }
            Err((path, error)) => {
                unreadable.get_or_insert((path, error));
            }
        }
    }
    let agent = above(held.id(), &mut launchers)?;
    // The walk read `/proc` by pid. If the caller has exited, its pid may have been reused while we read.
    if !matches!(held.exited(Duration::ZERO), Ok(false)) {
        return Err(unknown());
    }
    match agent {
        Above::Agent(record) => Ok(Caller::Agent(record)),
        // The record we could not read may be of a launcher above this caller. Until it goes, nobody (the owner
        // included) can start or stop agents, so say which file it is.
        Above::Top(boxes) => match unreadable {
            Some((path, error)) => {
                let fix = if path.ends_with("record.json") {
                    "; remove that file"
                } else {
                    ""
                };
                Err(refused(format!(
                    "{UNKNOWN}: cannot read {} ({error}){fix}",
                    path.display()
                )))
            }
            None => {
                outside_boxes(&boxes, || daemon_above(std::process::id()))?;
                person(procid::login(uid), uid)
            }
        },
    }
}

/// Walks up from `caller` by parent pid, to the first recorded launcher or to the top.
fn above(caller: ProcId, launchers: &mut Launchers) -> Result<Above, WireError> {
    let mut pid = caller.pid;
    let mut found = procid::stat(pid).ok_or_else(unknown)?;
    let mut boxes = Vec::new();
    for _ in 0..STEPS {
        if let Some(record) = launchers.remove(&(pid, found.start)) {
            return Ok(Above::Agent(Box::new(record)));
        }
        if unrecorded_launcher(pid) {
            return Err(unknown());
        }
        if runs_bwrap(pid) {
            boxes.push(ProcId {
                pid,
                start: found.start,
            });
        }
        if found.ppid == 0 {
            return Ok(Above::Top(boxes));
        }
        let parent = procid::stat(found.ppid).ok_or_else(unknown)?;
        // A parent can exit between the two reads above, and its pid go to a process outside the agent. If the
        // child is still here and still has that parent, the parent never exited, so `parent` is its stat.
        if !procid::stat(pid).is_some_and(|now| now.start == found.start && now.ppid == found.ppid)
        {
            return Err(unknown());
        }
        (pid, found) = (found.ppid, parent);
    }
    Err(unknown())
}

/// True when `pid` runs the launcher binary. Called for a pid that matches no readable record: `start` puts
/// the record only after the launcher has started the agent, so until then whatever the agent runs (a wrapper,
/// a startup hook) is under a launcher the registry does not know yet.
///
/// The match is on the file name alone (`(deleted)` is what `/proc` adds once the binary is replaced). An exe
/// that cannot be read counts as not a launcher: root's processes above a person answer so, and our own
/// launchers are always readable to `atmd`. Every mistake this can make is a refusal, never a wrong stamp.
fn unrecorded_launcher(pid: u32) -> bool {
    fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| named(&exe, LAUNCHER))
}

/// True when `pid` runs bubblewrap. Matched like the launcher; but an exe that cannot be read (a setuid bwrap
/// runs as root) falls back to the process name, which anyone can read. A box's outer bwrap is outside the box's
/// pid namespace, so nothing in the box can rename it. Every mistake this can make is a refusal.
fn runs_bwrap(pid: u32) -> bool {
    match fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) => named(&exe, BWRAP),
        Err(_) => fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.trim_end_matches('\n') == BWRAP),
    }
}

/// True when the file name of `exe` is `name`, also once `/proc` marks the binary as replaced.
fn named(exe: &std::path::Path, name: &str) -> bool {
    exe.file_name()
        .and_then(|file| file.to_str())
        .is_some_and(|file| file.strip_suffix(" (deleted)").unwrap_or(file) == name)
}

/// Refuses a caller that passed a box (`boxes`, met with no recorded launcher above them) unless every one of
/// them is also above this daemon: a box that holds both the caller and `atmd` (a private daemon an agent runs
/// in its own box) does not separate them. `daemon` lists the processes above `atmd`; it runs only when a box
/// was passed, and `None` (unreadable) is a refusal.
fn outside_boxes(
    boxes: &[ProcId],
    daemon: impl FnOnce() -> Option<Vec<ProcId>>,
) -> Result<(), WireError> {
    if boxes.is_empty() {
        return Ok(());
    }
    let daemon = daemon().ok_or_else(unknown)?;
    if boxes.iter().all(|found| daemon.contains(found)) {
        Ok(())
    } else {
        Err(refused(BOXED))
    }
}

/// `pid` and every process above it, by pid and start time. `None` when a step cannot be read, or a parent
/// exits while it is read (as in [`above`]).
fn daemon_above(pid: u32) -> Option<Vec<ProcId>> {
    let mut pid = pid;
    let mut found = procid::stat(pid)?;
    let mut chain = Vec::new();
    for _ in 0..STEPS {
        chain.push(ProcId {
            pid,
            start: found.start,
        });
        if found.ppid == 0 {
            return Some(chain);
        }
        let parent = procid::stat(found.ppid)?;
        if !procid::stat(pid).is_some_and(|now| now.start == found.start && now.ppid == found.ppid)
        {
            return None;
        }
        (pid, found) = (found.ppid, parent);
    }
    None
}

/// The person with this login. Today that is the login running `atmd`; the rule sits here so it can widen.
fn person(login: Option<String>, uid: u32) -> Result<Caller, WireError> {
    let name = login.ok_or_else(|| refused(format!("no login for uid {uid}")))?;
    name.parse()
        .map(Caller::Person)
        .map_err(|_| refused(format!("login {name} of uid {uid} cannot be an address")))
}

fn require_owner(uid: u32) -> Result<(), WireError> {
    // SAFETY: getuid has no arguments and cannot fail.
    if uid == unsafe { libc::getuid() } {
        Ok(())
    } else {
        Err(refused("the caller does not own this daemon"))
    }
}

const UNKNOWN: &str = "cannot tell who is calling";

const BOXED: &str = "cannot tell who is calling: it runs in a bwrap box that no agent of this daemon started \
     (a flatpak app or a bwrap wrapper of your own is such a box too); run atm from outside the box";

fn unknown() -> WireError {
    refused(UNKNOWN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_protocol::code;

    #[test]
    fn only_the_daemon_owner_can_be_a_caller() {
        let own = unsafe { libc::getuid() };
        assert!(require_owner(own).is_ok());
        assert_eq!(
            require_owner(own.wrapping_add(1)).unwrap_err().code,
            code::REFUSED
        );
    }

    fn at(pid: u32, start: u64) -> ProcId {
        ProcId { pid, start }
    }

    #[test]
    fn with_no_box_passed_the_daemon_is_not_read() {
        assert!(outside_boxes(&[], || panic!("read the daemon")).is_ok());
    }

    #[test]
    fn a_box_not_above_the_daemon_is_refused() {
        let error = outside_boxes(&[at(40, 7)], || Some(vec![at(9, 3), at(1, 1)])).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code::REFUSED, BOXED)
        );
    }

    #[test]
    fn a_box_above_the_daemon_too_does_not_count() {
        let daemon = || Some(vec![at(9, 3), at(2, 2), at(1, 1)]);
        assert!(outside_boxes(&[at(2, 2)], daemon).is_ok());
        // One box shared, one not: the caller is still in a box of its own.
        assert!(outside_boxes(&[at(40, 7), at(2, 2)], daemon).is_err());
    }

    #[test]
    fn a_box_matches_the_daemons_parent_by_pid_and_start_time() {
        let error = outside_boxes(&[at(2, 5)], || Some(vec![at(9, 3), at(2, 2)])).unwrap_err();
        assert_eq!(error.message, BOXED);
    }

    #[test]
    fn unreadable_daemon_parents_with_a_box_passed_are_refused() {
        let error = outside_boxes(&[at(2, 2)], || None).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code::REFUSED, UNKNOWN)
        );
    }

    #[test]
    fn the_daemons_own_parents_start_with_itself_and_end_at_the_top() {
        let chain = daemon_above(std::process::id()).unwrap();
        assert_eq!(chain.first().map(|p| p.pid), Some(std::process::id()));
        assert_eq!(
            chain.last().map(|p| procid::stat(p.pid).unwrap().ppid),
            Some(0)
        );
    }

    #[test]
    fn a_binary_is_named_by_its_file_name_also_once_replaced() {
        use std::path::Path;
        assert!(named(Path::new("/usr/bin/bwrap"), BWRAP));
        assert!(named(Path::new("/usr/bin/bwrap (deleted)"), BWRAP));
        assert!(!named(Path::new("/usr/bin/bwrapper"), BWRAP));
        assert!(!named(Path::new("/opt/bwrap/sh"), BWRAP));
    }

    #[test]
    fn a_login_becomes_a_person() {
        let address = person(Some("ada".into()), 1000).unwrap();
        assert_eq!(
            address.address(),
            atm_core::address::Address::Person("ada".into())
        );
    }

    #[test]
    fn a_uid_with_no_login_is_refused() {
        let error = person(None, 7).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code::REFUSED, "no login for uid 7")
        );
    }

    #[test]
    fn a_login_that_cannot_be_an_address_is_refused() {
        for name in ["_apt", "box$", ""] {
            let error = person(Some(name.into()), 105).unwrap_err();
            assert_eq!(
                (error.code, error.message),
                (
                    code::REFUSED.to_owned(),
                    format!("login {name} of uid 105 cannot be an address")
                )
            );
        }
    }
}
