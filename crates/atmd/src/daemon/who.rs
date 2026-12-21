//! Who is calling: an agent below a registered launcher, a channel below a scoped keeper, a check
//! below one of this daemon's registered check boxes, else the login that owns the daemon.
//! Nothing the caller says is used: the kernel names the process, and `/proc` names its parents.
//!
//! A channel's bridge runs below a keeper that `atmd` started and recorded by pid and start time, and the keeper
//! adopts whatever the bridge leaves behind, so a child that moves to its own session is still below it. A
//! keeper this daemon does not know (another daemon's, or one from before a crash that is still being stopped)
//! is a refusal, never the owner. This holds a bridge to its channel as long as its processes stay below the
//! keeper. This identity is independent of the bridge's optional filesystem box. Without that box, code that
//! sets out to leave the keeper (by having another service start a process for it) is taken for the owner like
//! any other of his processes.
//!
//! A keeper can be killed outright (out of memory, or a `kill -9` that matches its arguments). What it leaves
//! then has no keeper above it. `atmd` kills those processes before it reaps the keeper, and until a pass over
//! them finds nothing left, a caller in the session of a listed keeper that is not above it is refused. A pass
//! that fails does not count as nothing left: the keeper stays listed. Two cases are not covered: a keeper
//! killed while `atmd` itself is not running, and a process in a session of its own whose parent was gone
//! before a pass held that parent. The parent may be any process below the keeper, also an ordinary member of
//! its session, and may have gone before the keeper was killed, while the next pass was awaited, or between
//! a pass's scan and its hold. Both are taken for the owner.
//!
//! How `/proc` is mounted changes what a pass can see of the owner's own processes that are not dumpable (a
//! key agent, a setuid program). With `hidepid=1` they are listed but cannot be read: while one runs, anywhere
//! on the machine, every pass is an error and the keeper stays listed, until `atmd` is restarted. With
//! `hidepid=2` or `4` (systemd's `ProtectProc=invisible` and `ptraceable`) they are not in `/proc` at all for
//! `atmd`: the pass does not know of one below the dead keeper, does not end it, and a child of it in a session
//! of its own is the second case above.
//!
//! Whatever cannot be read is a refusal, never a person. An unrecognized bwrap box is refused too:
//! another daemon's schedule check may still reach this daemon's socket.
//!
//! One known limit: if a launcher is killed outright, a process of that agent that had moved to its own session
//! can survive, and with the record gone it is taken for a person (first plan, assumption 8; the sandbox design
//! closes it).

use super::auth::{agent_fence, Fence};
use super::channel::{Keeper, Scoped, CHILD_ARG};
use super::schedule_check::CheckCaller;
use super::{refused, Caller, Daemon};
use crate::procid::{self, AcceptedAt, Held};
use crate::registry::Registry;

use atm_core::id::ValidId;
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

/// This daemon's live channel keepers, keyed the same way.
type Keepers = HashMap<(u32, u64), Keeper>;

/// Owner and agents share one request table. Scoped channels and checks each have their own.
#[derive(Debug)]
pub(super) enum Who {
    /// With how a caller that is the owner's login came here.
    Local(Caller, Via),
    Channel(Scoped),
    Voice(Scoped, ValidId),
    Check(CheckCaller),
}

/// How a caller with the owner's login and no launcher above it reached this daemon. All three are the owner
/// for every request but the ones that update atm: there the owner must have asked himself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Via {
    /// Neither this daemon nor one of its channels is above it: a command the owner typed, or any process of
    /// his that is below neither.
    Owner,
    /// This daemon started it itself: an unboxed check, a usage probe, and whatever they run.
    Daemon,
    /// The bridge of an unrestricted channel. `update`: the channel's settings mark it for updates.
    Channel { name: ValidId, update: bool },
}

/// Where the walk up from a caller ended.
enum Above {
    /// At the first recorded launcher: this agent.
    Agent(Box<Record>),
    /// At the keeper of a guest-only channel of this daemon.
    Channel(Scoped),
    /// At the keeper of a channel that speaks for the owner but has its own authority.
    Voice(Scoped),
    /// At a check box recorded by this daemon.
    Check(CheckCaller),
    /// At the top, with no recorded launcher. Each bwrap passed on the way, and what of this daemon was: the
    /// keeper of an owner channel, or else the daemon itself.
    Top(Vec<ProcId>, Via),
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

/// The caller of a daemon that runs no channels: the owner or an agent.
pub fn caller(
    registry: &Registry,
    stream: &UnixStream,
    accepted: &Accepted,
) -> Result<Caller, WireError> {
    match identify(
        registry,
        || Ok(Keepers::new()),
        HashMap::new,
        stream,
        accepted,
    )? {
        Who::Local(Caller::Agent(record, _), _) => {
            Ok(Caller::Agent(record, Some(Fence::NoLiveRun)))
        }
        Who::Local(caller, _) => Ok(caller),
        Who::Channel(_) | Who::Voice(..) | Who::Check(_) => Err(unknown()),
    }
}

/// The caller of this daemon, with an agent's turn provenance from its verified run.
pub(super) fn who(d: &Daemon, stream: &UnixStream, accepted: &Accepted) -> Result<Who, WireError> {
    let mut who = identify(
        d.registry(),
        || d.channels().keepers(),
        || d.checks.snapshot(),
        stream,
        accepted,
    )?;
    match &mut who {
        Who::Local(Caller::Agent(record, peer), _) => *peer = agent_fence(d, record),
        // The store's owner and the verified login must agree, even if the login changed since startup.
        Who::Voice(_, owner) if !d.people().is_owner(owner.as_str()) => return Err(unknown()),
        _ => (),
    }
    Ok(who)
}

fn identify(
    registry: &Registry,
    keepers: impl FnOnce() -> io::Result<Keepers>,
    checks: impl FnOnce() -> HashMap<(u32, u64), CheckCaller>,
    stream: &UnixStream,
    accepted: &Accepted,
) -> Result<Who, WireError> {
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
    // After the caller connected, so the keeper of a bridge that calls as it starts is already listed.
    let mut keepers = keepers().map_err(|_| unknown())?;
    let found = above(
        held.id(),
        std::process::id(),
        &mut launchers,
        &mut keepers,
        &mut checks(),
    )?;
    // The walk read `/proc` by pid. If the caller has exited, its pid may have been reused while we read.
    if !matches!(held.exited(Duration::ZERO), Ok(false)) {
        return Err(unknown());
    }
    match found {
        Above::Agent(record) => Ok(Who::Local(Caller::Agent(record, None), Via::Owner)),
        Above::Channel(channel) => Ok(Who::Channel(channel)),
        Above::Voice(channel) => {
            login_id(procid::login(uid), uid).map(|owner| Who::Voice(channel, owner))
        }
        Above::Check(check) => Ok(Who::Check(check)),
        // The record we could not read may be of a launcher above this caller. Until it goes, nobody (the owner
        // included) can start or stop agents, so say which file it is.
        Above::Top(boxes, via) => match unreadable {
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
                person(procid::login(uid), uid).map(|owner| Who::Local(owner, via))
            }
        },
    }
}

/// Walks up from `caller` to the first recorded launcher, scoped keeper or check box, or to the top.
/// `daemon` is this daemon's pid: its own while it runs, so a process met under that pid is this daemon.
fn above(
    caller: ProcId,
    daemon: u32,
    launchers: &mut Launchers,
    keepers: &mut Keepers,
    checks: &mut HashMap<(u32, u64), CheckCaller>,
) -> Result<Above, WireError> {
    let mut pid = caller.pid;
    let mut found = procid::stat(pid).ok_or_else(unknown)?;
    let mut boxes = Vec::new();
    let mut sessions = Vec::new();
    let mut via = Via::Owner;
    for _ in 0..STEPS {
        sessions.push(found.sid);
        if let Some(check) = checks.remove(&(pid, found.start)) {
            return Ok(Above::Check(check));
        }
        if let Some(record) = launchers.remove(&(pid, found.start)) {
            return Ok(Above::Agent(Box::new(record)));
        }
        if unrecorded_launcher(pid) {
            return Err(unknown());
        }
        match keepers.remove(&(pid, found.start)) {
            Some(Keeper::Scoped(channel)) => return Ok(Above::Channel(channel)),
            Some(Keeper::Voice(channel)) => return Ok(Above::Voice(channel)),
            // An unrestricted channel acts as the owner: the walk goes on as for any of his processes.
            // The first one met is the channel the caller is of: nearest to it.
            Some(Keeper::Owner { name, update }) => {
                if via == Via::Owner {
                    via = Via::Channel { name, update };
                }
            }
            None if unlisted_keeper(pid) => return Err(unknown()),
            None => (),
        }
        if pid == daemon && via == Via::Owner {
            via = Via::Daemon;
        }
        if runs_bwrap(pid) {
            boxes.push(ProcId {
                pid,
                start: found.start,
            });
        }
        if found.ppid == 0 {
            // A keeper adopts whatever its tree orphans, so while it lives it is above every member of its
            // session and was passed on the way up. A member with no keeper above is what a killed keeper
            // left: not the owner. A listed keeper is not reaped yet, so its pid is still its session's alone.
            if keepers.keys().any(|(keeper, _)| sessions.contains(keeper)) {
                return Err(unknown());
            }
            return Ok(Above::Top(boxes, via));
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

/// True when `pid` is a channel keeper: `atmd` run with [`CHILD_ARG`] as its first argument. Called for a pid
/// that is no keeper of this daemon's live channels, so this one belongs to another daemon, or to this one from
/// before a crash, and what its channel may do is not known here. A keeper is our own code and never changes its
/// arguments. One that cannot be read counts as not a keeper, like an unreadable launcher.
fn unlisted_keeper(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| keeper_arguments(&line))
}

/// True when a `/proc/<pid>/cmdline` has [`CHILD_ARG`] as its first argument.
fn keeper_arguments(cmdline: &[u8]) -> bool {
    cmdline.split(|&byte| byte == 0).nth(1) == Some(CHILD_ARG.as_bytes())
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
    login_id(login, uid).map(Caller::Person)
}

fn login_id(login: Option<String>, uid: u32) -> Result<ValidId, WireError> {
    let name = login.ok_or_else(|| refused(format!("no login for uid {uid}")))?;
    name.parse()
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

    fn this_process() -> ProcId {
        let pid = std::process::id();
        at(pid, procid::stat(pid).unwrap().start)
    }

    fn scoped() -> Scoped {
        Scoped {
            name: "relay".parse().unwrap(),
            people: vec!["ada".parse().unwrap()],
            attachments: None,
        }
    }

    fn walk(keepers: impl IntoIterator<Item = ((u32, u64), Keeper)>) -> Result<Above, WireError> {
        walk_below(0, keepers)
    }

    /// The walk up from this test, in a daemon whose pid is `daemon`.
    fn walk_below(
        daemon: u32,
        keepers: impl IntoIterator<Item = ((u32, u64), Keeper)>,
    ) -> Result<Above, WireError> {
        above(
            this_process(),
            daemon,
            &mut Launchers::new(),
            &mut keepers.into_iter().collect(),
            &mut HashMap::new(),
        )
    }

    #[test]
    fn a_caller_at_or_below_a_scoped_keeper_is_that_channel() {
        let me = this_process();
        let matched = |found| matches!(found, Ok(Above::Channel(channel)) if channel.name == scoped().name && channel.people == scoped().people);
        let found = walk([((me.pid, me.start), Keeper::Scoped(scoped()))]);
        assert!(matched(found));
        // Below it too: the keeper here is this test's parent.
        let parent = procid::stat(me.pid).unwrap().ppid;
        let start = procid::stat(parent).unwrap().start;
        let found = walk([((parent, start), Keeper::Scoped(scoped()))]);
        assert!(matched(found));
    }

    #[test]
    fn a_check_is_matched_by_its_ancestors_pid_and_start_time() {
        let me = this_process();
        let pid = procid::stat(me.pid).unwrap().ppid;
        let start = procid::stat(pid).unwrap().start;
        let walk = |start| {
            above(
                me,
                0,
                &mut Launchers::new(),
                &mut Keepers::new(),
                &mut HashMap::from([(
                    (pid, start),
                    CheckCaller {
                        seat: "checker".parse().unwrap(),
                        can_read_usage: false,
                    },
                )]),
            )
        };
        assert!(matches!(walk(start), Ok(Above::Check(check)) if check.seat.as_str() == "checker"));
        assert!(matches!(walk(start + 1), Ok(Above::Top(..))));
    }

    #[test]
    fn a_keeper_is_matched_by_pid_and_start_time_together() {
        // The keeper's pid, given to a later process: not the keeper.
        let me = this_process();
        let found = walk([((me.pid, me.start + 1), Keeper::Scoped(scoped()))]);
        assert!(!matches!(found, Ok(Above::Channel(_))));
    }

    #[test]
    fn the_keeper_of_a_channel_with_no_people_line_does_not_end_the_walk() {
        let me = this_process();
        let found = walk([((me.pid, me.start), owner_keeper("web", false))]);
        assert!(!matches!(found, Ok(Above::Channel(_))));
    }

    fn owner_keeper(name: &str, update: bool) -> Keeper {
        Keeper::Owner {
            name: name.parse().unwrap(),
            update,
        }
    }

    /// How the walk up from this test says it came, in a daemon whose pid is `daemon`.
    fn came(daemon: u32, keepers: impl IntoIterator<Item = ((u32, u64), Keeper)>) -> Via {
        match walk_below(daemon, keepers) {
            Ok(Above::Top(_, via)) => via,
            _ => panic!("the walk did not reach the top"),
        }
    }

    #[test]
    fn the_walk_says_whether_the_daemon_or_one_of_its_owner_channels_is_above_the_caller() {
        let me = this_process();
        let parent = procid::stat(me.pid).unwrap().ppid;
        let start = procid::stat(parent).unwrap().start;
        let channel = |name: &str, update| Via::Channel {
            name: name.parse().unwrap(),
            update,
        };
        // No daemon above: one of the owner's own processes.
        assert_eq!(came(0, []), Via::Owner);
        // The daemon is this test's parent, as it is of a schedule's check command.
        assert_eq!(came(parent, []), Via::Daemon);
        // Below the keeper of a channel with no `people` line: that channel, with the mark its settings give.
        for update in [false, true] {
            let keeper = [((me.pid, me.start), owner_keeper("web", update))];
            assert_eq!(came(parent, keeper), channel("web", update));
        }
        // A bridge that starts another channel's kind of process is still the channel nearest to it.
        let nested = [
            ((me.pid, me.start), owner_keeper("relay", false)),
            ((parent, start), owner_keeper("web", true)),
        ];
        assert_eq!(came(0, nested), channel("relay", false));
        // A keeper above the daemon is not between the daemon and the caller.
        let above_daemon = [((parent, start), owner_keeper("web", true))];
        assert_eq!(came(me.pid, above_daemon), Via::Daemon);
    }

    #[test]
    fn a_caller_in_a_listed_keepers_session_with_no_keeper_above_is_refused() {
        // With no keepers this test's process is the owner's: the walk reaches the top.
        assert!(matches!(walk([]), Ok(Above::Top(..))));
        // The same walk when this session is that of a listed keeper which is not above us (it was killed).
        let session = procid::stat(std::process::id()).unwrap().sid;
        for keeper in [owner_keeper("web", false), Keeper::Scoped(scoped())] {
            let error = walk([((session, 0), keeper)]).err().unwrap();
            assert_eq!(error.message, UNKNOWN);
        }
        // Another keeper's session is not ours.
        assert!(matches!(
            walk([((u32::MAX, 0), Keeper::Scoped(scoped()))]),
            Ok(Above::Top(..))
        ));
    }

    #[test]
    fn a_keeper_is_known_by_its_first_argument() {
        assert!(keeper_arguments(
            b"/usr/bin/atmd\0--channel-child\0/opt/relay\0run\0"
        ));
        assert!(!keeper_arguments(b"/usr/bin/atmd\0"));
        assert!(!keeper_arguments(b"/opt/relay\0run\0--channel-child\0"));
        assert!(!keeper_arguments(b"/usr/bin/atmd\0--channel-children\0"));
        assert!(!keeper_arguments(b""));
        assert!(!unlisted_keeper(std::process::id()));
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
