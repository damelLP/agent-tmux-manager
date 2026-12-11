//! Process identity: a pid with its start time, and signalling that cannot reach a process that reused the pid.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use atm_core::procid::ProcId;

/// What `/proc/<pid>/stat` says about a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub ppid: u32,
    /// Session id: the pid of the session's leader.
    pub sid: u32,
    pub start: u64,
    /// Exited but not yet reaped. Its pid and start time stay readable until then.
    pub zombie: bool,
}

/// The process at the other end of a Unix socket, as the kernel reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub pid: u32,
    pub uid: u32,
}

/// `SO_PEERCRED` of `stream`: the process that connected it (or made it, for a pair), as it was then.
pub fn peer(stream: &UnixStream) -> io::Result<Peer> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` live past the call, and `len` is the size of `cred`.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Peer {
        pid: cred.pid as u32,
        uid: cred.uid,
    })
}

/// Probe a socket we know has a live peer. Only an unsupported option should select the weaker identity.
pub(crate) fn lacks_peer_pidfd() -> bool {
    let Ok((stream, _peer)) = UnixStream::pair() else {
        return false;
    };
    matches!(peer_pidfd(&stream), Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT))
}

fn peer_pidfd(stream: &UnixStream) -> io::Result<OwnedFd> {
    let mut fd: libc::c_int = -1;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `fd` and `len` live past the call, and `len` is the size of `fd`.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &mut len,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful SO_PEERPIDFD returns a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The login of the user running atmd: the person it knows first.
pub fn own_login() -> Option<String> {
    // SAFETY: getuid takes nothing and cannot fail.
    login(unsafe { libc::getuid() })
}

/// The login name of `uid`. `None` when it has none.
pub fn login(uid: u32) -> Option<String> {
    let mut buf = vec![0; 1024];
    loop {
        // SAFETY: all-zero is a valid `passwd`: integers and null pointers.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a live local, and `buf.len()` is the size of `buf`.
        let err =
            unsafe { libc::getpwuid_r(uid, &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) };
        match err {
            libc::EINTR => {}
            libc::ERANGE if buf.len() < 1 << 20 => buf.resize(buf.len() * 4, 0),
            0 if !found.is_null() => {
                // SAFETY: on success `pw_name` is a NUL-terminated string inside `buf`, which is still alive.
                let name = unsafe { CStr::from_ptr(entry.pw_name) };
                return name.to_str().ok().map(str::to_owned);
            }
            _ => return None,
        }
    }
}

/// Reads `/proc/<pid>/stat`. `None` when no process has this pid.
pub fn stat(pid: u32) -> Option<Stat> {
    read_stat(pid).ok().flatten()
}

/// Reads `/proc/<pid>/stat`. `None` when no process has this pid; an error when that cannot be told.
fn read_stat(pid: u32) -> io::Result<Option<Stat>> {
    Ok(read_gone_ok(format!("/proc/{pid}/stat"))?.and_then(|line| parse(&line)))
}

/// Reads a file of `/proc`. `None` when its process or thread is gone.
fn read_gone_ok(path: String) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err) if gone(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// What reading `/proc` says of a process or thread that went away before or during the read.
fn gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

/// Fields are counted after the last `)`: the name (field 2) can hold spaces and parentheses.
fn parse(line: &str) -> Option<Stat> {
    let mut fields = line.get(line.rfind(')')? + 1..)?.split_ascii_whitespace();
    let state = fields.next()?; // field 3
    let ppid = fields.next()?.parse().ok()?; // field 4
    let sid = fields.nth(1)?.parse().ok()?; // field 6
    let threads: u64 = fields.nth(13)?.parse().ok()?; // field 20
    let start = fields.nth(1)?.parse().ok()?; // field 22
                                              // The leader shows `Z` as soon as it exits, while other threads of the process may still run.
    let zombie = matches!(state, "X" | "x") || (state == "Z" && threads == 1);
    Some(Stat {
        ppid,
        sid,
        start,
        zombie,
    })
}

/// `ProcId`s read from `/proc`.
pub trait ProcIdExt {
    /// The live process that has this pid now. `None` when there is none or it is a zombie.
    fn of(pid: u32) -> Option<ProcId>;
    /// This process. `None` only if its own `/proc` stat cannot be read.
    fn me() -> Option<ProcId>;
}

impl ProcIdExt for ProcId {
    fn of(pid: u32) -> Option<ProcId> {
        let found = stat(pid).filter(|found| !found.zombie)?;
        Some(ProcId {
            pid,
            start: found.start,
        })
    }

    fn me() -> Option<ProcId> {
        ProcId::of(std::process::id())
    }
}

/// The boot clock sampled right after accept, before the daemon hands the socket to a worker.
pub(crate) struct AcceptedAt(Option<libc::timespec>);

impl AcceptedAt {
    pub(crate) fn now() -> Self {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is writable and lives past the call.
        let got = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut time) };
        Self((got == 0).then_some(time))
    }

    pub(crate) fn ticks(self) -> io::Result<u64> {
        let time = self.0.ok_or_else(|| io::Error::other("no accept time"))?;
        // /proc stat's starttime is in USER_HZ ticks since boot. Since Linux 5.11 it applies the
        // reader's time namespace boot offset, just as CLOCK_BOOTTIME does. Earlier time
        // namespaces with a nonzero boot offset do not have that shared basis.
        // SAFETY: sysconf takes one integer and touches no memory of ours.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return Err(io::Error::other("no clock tick rate"));
        }
        let sec = u128::try_from(time.tv_sec).map_err(io::Error::other)?;
        let nsec = u128::try_from(time.tv_nsec).map_err(io::Error::other)?;
        let hz = hz as u128;
        u64::try_from(sec * hz + nsec * hz / 1_000_000_000).map_err(io::Error::other)
    }
}

/// A live process held by pidfd. A signal sent through it reaches that process or nothing.
pub struct Held {
    fd: OwnedFd,
    id: ProcId,
}

impl Held {
    /// Holds the process `id` names. `None` if it is gone, a zombie, or the pid now has another start time.
    pub fn open(id: ProcId) -> io::Result<Option<Held>> {
        Ok(Held::open_pid(id.pid)?.filter(|held| held.id == id))
    }

    /// Holds whatever live process has this pid now.
    pub fn open_pid(pid: u32) -> io::Result<Option<Held>> {
        Ok(open_stat(pid)?.map(|(held, _)| held))
    }

    /// Holds the process that connected `stream` (or made it, for a pair). `None` once it has exited.
    ///
    /// The kernel makes the pidfd for that very process (`SO_PEERPIDFD`, Linux 6.5), so a process that has taken
    /// its pid since the connect is never held in its place.
    pub fn connected(stream: &UnixStream) -> io::Result<Option<Held>> {
        let pid = peer(stream)?.pid;
        let fd = match peer_pidfd(stream) {
            Ok(fd) => fd,
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some(found) = stat(pid).filter(|found| !found.zombie) else {
            return Ok(None);
        };
        let id = ProcId {
            pid,
            start: found.start,
        };
        let held = Held { fd, id };
        // Stat first, liveness second: a process still alive after its stat was read is the one the stat described.
        Ok((!held.exited(Duration::ZERO)?).then_some(held))
    }

    pub(crate) fn connected_by_pid(pid: u32, accept_ticks: u64) -> io::Result<Option<Held>> {
        let Some((held, found)) = open_stat(pid)? else {
            return Ok(None);
        };
        // Called as part of accept, before a peer can delay authentication by withholding its
        // request. Reuse between connect and taking this hold at accept can still go undetected.
        Ok((found.start <= accept_ticks && !held.exited(Duration::ZERO)?).then_some(held))
    }

    pub fn id(&self) -> ProcId {
        self.id
    }

    /// Sends `signal` to the held process. A process that is already gone is not an error.
    pub fn signal(&self, signal: i32) -> io::Result<()> {
        // SAFETY: an owned pidfd, an integer signal, a null siginfo and no flags, as the syscall allows.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if sent < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err);
            }
        }
        Ok(())
    }

    /// Waits up to `wait` for the held process to exit. `true` once it has (it may not be reaped yet).
    pub fn exited(&self, wait: Duration) -> io::Result<bool> {
        let deadline = Instant::now().checked_add(wait);
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ms = deadline.map_or(-1, |deadline| {
                let left = deadline.saturating_duration_since(Instant::now());
                i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
            });
            // SAFETY: `poll` is one valid pollfd and lives past the call.
            match unsafe { libc::poll(&mut poll, 1, ms) } {
                -1 => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                0 if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                    return Ok(false)
                }
                0 => {}
                _ if poll.revents & libc::POLLIN != 0 => return Ok(true),
                _ => return Err(io::Error::other("unexpected pidfd poll events")),
            }
        }
    }
}

/// Opens a pidfd for `pid`, THEN reads its stat. In that order the stat is of the held process, unless that
/// process has since been reaped; and then the pidfd reaches nothing, whoever has the pid now.
fn open_stat(pid: u32) -> io::Result<Option<(Held, Stat)>> {
    // SAFETY: pidfd_open takes two integers and touches no memory of ours.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(err)
        };
    }
    // SAFETY: a successful pidfd_open returns a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let live = read_stat(pid)?.filter(|found| !found.zombie);
    Ok(live.map(|found| {
        (
            Held {
                fd,
                id: ProcId {
                    pid,
                    start: found.start,
                },
            },
            found,
        )
    }))
}

/// One pass over `/proc`: every process with its stat. A process that cannot be read is an error, not a gap.
fn scan() -> io::Result<Vec<(u32, Stat)>> {
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let pid: Option<u32> = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let Some(pid) = pid else { continue };
        if let Some(found) = read_stat(pid)? {
            all.push((pid, found));
        }
    }
    Ok(all)
}

/// Every process below `root` by parent pid, from one scan of `/proc`. `root` itself is not included.
pub fn descendants(root: u32) -> Vec<u32> {
    let all = scan().unwrap_or_default();
    let mut found = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for &(pid, entry) in &all {
            if entry.ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                parents.push(pid);
            }
        }
    }
    found
}

/// SIGKILLs everything below `root`, in one pass. Returns how many processes were signalled.
pub fn kill_tree(root: u32) -> usize {
    signal_tree(root, libc::SIGKILL)
}

/// Signals verified descendants in one pass. The caller must keep `root` alive throughout.
pub(crate) fn signal_tree(root: u32, signal: i32) -> usize {
    // Hold first, scan again second: a pid that was reused between the two scans is held as the newcomer, and
    // the newcomer is signalled only if it too is below `root`.
    let held: Vec<Held> = descendants(root)
        .into_iter()
        .filter_map(|pid| Held::open_pid(pid).ok().flatten())
        .collect();
    let still = descendants(root);
    held.iter()
        .filter(|held| still.contains(&held.id.pid) && held.signal(signal).is_ok())
        .count()
}

/// How many scans of `/proc` one pass of [`kill_left_by_unreaped`] gives a tree to come to a stop.
const STOP_SCANS: usize = 32;

/// One pass at ending what a session leader that died left behind: the live members of its session, what is
/// below them, and the sessions they lead. Returns how many live processes it found and killed. Only `Ok(0)`
/// means nothing is left; an error means the pass could not tell, or could not signal what it found.
///
/// The caller is the leader's parent and has not reaped it yet. Until it does, the leader's pid, which is the
/// session's number, cannot go to another process, so a live member of that session is the leader's own.
///
/// The tree is stopped before any of it is killed. A stopped process starts nothing, so once every process
/// found has stopped and a scan made after that finds no more, the tree is whole. Killing as they are found
/// would let a process in a session of its own start a child after the scan that nothing leads to once its
/// parent is dead. Each process is held before it is signalled and then checked again: a member by its
/// session, the others by a parent or a session leader of the tree that is still alive.
///
/// A process may never read as stopped: one waiting inside the kernel for a `vfork` child that is itself
/// stopped, say. After [`STOP_SCANS`] scans the pass kills what it holds anyway, and the next pass looks again.
/// An error leaves what was stopped so far stopped, for the next pass to find.
pub fn kill_left_by_unreaped(leader: u32) -> io::Result<usize> {
    let mut tree: HashMap<u32, Held> = HashMap::new();
    let mut stopped = false;
    for _ in 0..STOP_SCANS {
        let more = stop_more(leader, &mut tree)?;
        if stopped && !more {
            break;
        }
        stopped = true;
        for (&pid, held) in &tree {
            stopped &= held.exited(Duration::ZERO)? || at_a_stop(pid)?;
        }
    }
    for held in tree.values() {
        held.signal(libc::SIGKILL)?;
    }
    Ok(tree.len())
}

/// One scan: holds and stops every live process of the dead leader's tree that `tree` does not have yet.
/// `true` if it found any.
fn stop_more(leader: u32, tree: &mut HashMap<u32, Held>) -> io::Result<bool> {
    let mut more = false;
    for (pid, found) in scan()? {
        let known = tree
            .get(&pid)
            .is_some_and(|held| held.id.start == found.start);
        let linked = found.sid == leader
            || [found.ppid, found.sid]
                .iter()
                .any(|up| tree.contains_key(up));
        if found.zombie || pid == leader || known || !linked {
            continue;
        }
        if let Some(held) = hold_left(leader, pid, tree)? {
            held.signal(libc::SIGSTOP)?;
            tree.insert(pid, held);
            more = true;
        }
    }
    Ok(more)
}

/// Holds `pid` if it is alive and is the dead leader's: a member of its session, or a child or session member
/// of a process of `tree` that is still alive. Stat first, liveness second: a process still alive after its
/// stat was read is the one the stat described, and so is the parent or session leader the stat names.
fn hold_left(leader: u32, pid: u32, tree: &HashMap<u32, Held>) -> io::Result<Option<Held>> {
    let Some((held, found)) = open_stat(pid)? else {
        return Ok(None);
    };
    let mut ours = found.sid == leader;
    for up in [found.ppid, found.sid] {
        if let Some(above) = tree.get(&up) {
            ours |= !above.exited(Duration::ZERO)?;
        }
    }
    Ok((ours && !held.exited(Duration::ZERO)?).then_some(held))
}

/// Whether every thread of `pid` is stopped or gone, so that none of them can start a process.
fn at_a_stop(pid: u32) -> io::Result<bool> {
    let threads = match fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(threads) => threads,
        Err(err) if gone(&err) => return Ok(true),
        Err(err) => return Err(err),
    };
    for thread in threads {
        let thread = match thread {
            Ok(thread) => thread,
            Err(err) if gone(&err) => return Ok(true),
            Err(err) => return Err(err),
        };
        let stat = format!("{}/stat", thread.path().display());
        if read_gone_ok(stat)?.is_some_and(|line| !state_is_stopped(&line)) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The state of one stat line (field 3): stopped by a signal or a tracer, or dead.
fn state_is_stopped(line: &str) -> bool {
    let after_name = line.rfind(')').and_then(|end| line.get(end + 1..));
    let state = after_name.and_then(|rest| rest.split_ascii_whitespace().next());
    matches!(state, Some("T" | "t" | "Z" | "X" | "x"))
}

/// What one `kill_session` pass did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sweep {
    /// This many processes were signalled. 0 means the session has no live member left.
    Signalled(usize),
    /// The session's number still has live members, but neither the leader nor the agent is there to prove
    /// they are ours. Nothing was signalled.
    CannotVerify,
}

/// SIGKILLs the members of the session `leader` led, in one pass.
///
/// A session's number is its leader's pid, and a stranger's session can get that number once every member of
/// ours is gone. So members are signalled only while the leader, or `agent` if it is still in the session, is
/// verified alive by pid and start time: a live member keeps the number ours. That proving process is
/// signalled last.
pub fn kill_session(leader: ProcId, agent: ProcId) -> io::Result<Sweep> {
    // Another process has the leader's pid. A pid is not reused while any member of its old session lives,
    // so ours are all gone and any session with this number is a stranger's.
    if stat(leader.pid).is_some_and(|found| found.start != leader.start) {
        return Ok(Sweep::Signalled(0));
    }
    let members: Vec<u32> = scan()?
        .into_iter()
        .filter(|(_, found)| found.sid == leader.pid && !found.zombie)
        .map(|(pid, _)| pid)
        .collect();
    if members.is_empty() {
        return Ok(Sweep::Signalled(0));
    }
    let Some(proof) = proof(leader, agent)? else {
        return Ok(Sweep::CannotVerify);
    };
    let mut killed = 0;
    let mut failed = None;
    for pid in members.into_iter().filter(|&pid| pid != proof.id.pid) {
        // An error on one member must not shield the rest: finish the pass, then report the first.
        match kill_member(leader.pid, pid, &proof) {
            Ok(true) => killed += 1,
            Ok(false) => {}
            Err(err) => failed = failed.or(Some(err)),
        }
    }
    if let Some(err) = failed {
        return Err(err);
    }
    proof.signal(libc::SIGKILL)?;
    Ok(Sweep::Signalled(killed + 1))
}

/// Holds the leader, or else the agent, if it is alive and in the leader's session.
fn proof(leader: ProcId, agent: ProcId) -> io::Result<Option<Held>> {
    for id in [leader, agent] {
        if let Some(held) = Held::open(id)? {
            if proves(&held, leader.pid)? {
                return Ok(Some(held));
            }
        }
    }
    Ok(None)
}

/// True while `held` is alive and a member of session `sid`. Stat first, liveness second: a process still
/// alive after its stat was read is the one the stat described.
fn proves(held: &Held, sid: u32) -> io::Result<bool> {
    let member = stat(held.id.pid).is_some_and(|found| found.sid == sid);
    Ok(member && !held.exited(Duration::ZERO)?)
}

/// Holds `pid`, then signals it only if it is in session `sid` and the proof still stands. The proof was
/// alive and in the session before the hold and after the check, so the number was ours throughout.
fn kill_member(sid: u32, pid: u32, proof: &Held) -> io::Result<bool> {
    let Some((held, found)) = open_stat(pid)? else {
        return Ok(false);
    };
    if found.sid != sid || !proves(proof, sid)? {
        return Ok(false);
    }
    held.signal(libc::SIGKILL)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    /// A test-owned child, plus other processes it started; all killed, and the child reaped, on drop.
    struct Kid {
        child: Child,
        others: Vec<u32>,
    }

    impl Kid {
        fn spawn(program: &str, args: &[&str]) -> Kid {
            let child = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            Kid {
                child,
                others: Vec::new(),
            }
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }
    }

    impl Drop for Kid {
        fn drop(&mut self) {
            for &pid in &self.others {
                // SAFETY: plain syscall on a process this test started.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn parse_handles_spaces_and_parens() {
        let line =
            "12 (a b) c)) S 1 12 7 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 4242 1000 50 99\n";
        assert_eq!(
            parse(line),
            Some(Stat {
                ppid: 1,
                sid: 7,
                start: 4242,
                zombie: false
            })
        );
        // A leader that exited while other threads still run is not a zombie yet; alone, it is.
        let threads =
            |n: u32| format!("12 (x) Z 1 12 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 {n} 0 4242 0\n");
        assert!(!parse(&threads(2)).unwrap().zombie);
        assert!(parse(&threads(1)).unwrap().zombie);
        assert_eq!(parse("12 (x) S 1 12"), None);
    }

    #[test]
    fn peer_of_a_pair_is_this_process() {
        let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        // SAFETY: getuid takes nothing and cannot fail.
        let uid = unsafe { libc::getuid() };
        assert_eq!(
            peer(&ours).unwrap(),
            Peer {
                pid: std::process::id(),
                uid
            }
        );
    }

    #[test]
    fn connected_holds_whoever_made_the_socket() {
        if lacks_peer_pidfd() {
            return;
        }
        let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let held = Held::connected(&ours).unwrap().unwrap();
        assert_eq!(Some(held.id()), ProcId::me());
        assert!(!held.exited(Duration::ZERO).unwrap());
    }

    #[test]
    fn pid_fallback_refuses_a_process_started_after_accept() {
        let process = ProcId::me().unwrap();
        // Synthetic accept times on either side of the guard, against a real pidfd and /proc stat.
        assert!(Held::connected_by_pid(process.pid, process.start - 1)
            .unwrap()
            .is_none());
        let held = Held::connected_by_pid(process.pid, process.start)
            .unwrap()
            .unwrap();
        assert_eq!(held.id(), process);
    }

    #[test]
    fn login_names_this_user_and_no_other() {
        // SAFETY: getuid takes nothing and cannot fail.
        let uid = unsafe { libc::getuid() };
        let id = Command::new("id").arg("-un").output().unwrap();
        let name = String::from_utf8(id.stdout).unwrap().trim().to_owned();
        assert!(!name.is_empty());
        assert_eq!(login(uid), Some(name));
        assert_eq!(login(4_000_000_000), None);
    }

    #[test]
    fn of_reads_me() {
        assert_eq!(ProcId::of(std::process::id()), ProcId::me());
    }

    #[test]
    fn of_is_none_for_zombie_and_missing() {
        let mut kid = Kid::spawn("true", &[]);
        let pid = kid.pid();
        until("true to exit", || stat(pid).is_some_and(|s| s.zombie));
        assert_eq!(ProcId::of(pid), None);
        kid.child.wait().unwrap();
        assert_eq!(stat(pid), None);
        assert_eq!(ProcId::of(pid), None);
    }

    #[test]
    fn open_refuses_wrong_start() {
        let kid = Kid::spawn("sleep", &["30"]);
        let real = ProcId::of(kid.pid()).unwrap();
        let wrong = ProcId {
            pid: real.pid,
            start: real.start + 1,
        };
        assert!(Held::open(wrong).unwrap().is_none());
        assert_eq!(ProcId::of(kid.pid()), Some(real));
    }

    #[test]
    fn signal_then_exited() {
        let kid = Kid::spawn("sleep", &["30"]);
        let real = ProcId::of(kid.pid()).unwrap();
        let held = Held::open(real).unwrap().unwrap();
        assert_eq!(held.id(), real);
        assert!(!held.exited(Duration::ZERO).unwrap());
        held.signal(libc::SIGTERM).unwrap();
        assert!(held.exited(Duration::from_secs(2)).unwrap());
    }

    #[test]
    fn descendants_lists_grandchildren() {
        let mut kid = Kid::spawn("sh", &["-c", "sleep 30 & sleep 30 & wait"]);
        let sh = kid.pid();
        until("two children", || descendants(sh).len() == 2);
        kid.others = descendants(sh);
        assert!(kid.others.iter().all(|&pid| stat(pid).unwrap().ppid == sh));
        assert!(!kid.others.contains(&sh));
    }

    #[test]
    fn kill_tree_ends_a_setsid_child() {
        let mut kid = Kid::spawn("sh", &["-c", "setsid sleep 30 & wait"]);
        let sh = kid.pid();
        until("a child in its own session", || {
            descendants(sh)
                .first()
                .is_some_and(|&pid| stat(pid).is_some_and(|s| s.sid == pid))
        });
        kid.others = descendants(sh);
        let sleep = kid.others[0];
        assert_eq!(kill_tree(sh), 1);
        until("the sleep to end", || ProcId::of(sleep).is_none());
    }

    #[test]
    fn what_an_unreaped_leader_left_is_killed_in_its_session_and_below_it() {
        // The leader has one member, which has a child in a session of its own.
        let inner = "setsid sleep 30 & echo $!; exec sleep 30";
        let script = format!("sh -c '{inner}' & echo $!; wait");
        let mut kid = Kid::spawn("setsid", &["sh", "-c", &script]);
        let leader = kid.pid();
        let mut lines = BufReader::new(kid.child.stdout.take().unwrap()).lines();
        let mut pid = || lines.next().unwrap().unwrap().parse::<u32>().unwrap();
        kid.others = vec![pid(), pid()];
        let own_session = |pid: u32| stat(pid).is_some_and(|s| s.sid == pid);
        until("the child's own session", || {
            kid.others.iter().any(|&pid| own_session(pid))
        });
        let (outside, member): (Vec<u32>, Vec<u32>) =
            kid.others.iter().partition(|&&pid| own_session(pid));
        let (outside, member) = (outside[0], member[0]);
        assert_eq!(stat(member).unwrap().sid, leader);
        assert_eq!(stat(outside).unwrap().ppid, member);

        // SAFETY: plain syscall on a process this test started. It is not reaped: `kid` still holds it.
        unsafe { libc::kill(leader as libc::pid_t, libc::SIGKILL) };
        until("the leader to die", || {
            stat(leader).is_some_and(|s| s.zombie)
        });
        assert_eq!(kill_left_by_unreaped(leader).unwrap(), 2);
        until("both to end", || {
            ProcId::of(member).is_none() && ProcId::of(outside).is_none()
        });
        assert_eq!(kill_left_by_unreaped(leader).unwrap(), 0);
    }

    #[test]
    fn what_keeps_forking_in_a_session_of_its_own_leaves_nothing_behind() {
        // The leader's one member has a child in a session of its own that starts children without pause.
        // Killed as they are found, one started after the scan would outlive its parent in a session that
        // nothing leads to; they live for a minute, far longer than this test waits.
        let forking = "echo $$; i=0; while [ $i -lt 1500 ]; do sleep 60 & i=$((i+1)); done; wait";
        // Each shell hands the loop on as its `$0`, so no quoting is nested.
        let script = "sh -c 'setsid sh -c \"$0\" & exec sleep 60' \"$0\" & wait";
        let mut kid = Kid::spawn("setsid", &["sh", "-c", script, forking]);
        let leader = kid.pid();
        let mut lines = BufReader::new(kid.child.stdout.take().unwrap()).lines();
        let forker: u32 = lines.next().unwrap().unwrap().parse().unwrap();
        kid.others = vec![forker];
        let in_its_session = || -> Vec<u32> {
            let all = scan().unwrap().into_iter();
            all.filter(|(_, s)| s.sid == forker && !s.zombie)
                .map(|(pid, _)| pid)
                .collect()
        };
        until("its first children", || in_its_session().len() > 2);

        // SAFETY: plain syscall on a process this test started. It is not reaped: `kid` still holds it.
        unsafe { libc::kill(leader as libc::pid_t, libc::SIGKILL) };
        until("the leader to die", || {
            stat(leader).is_some_and(|s| s.zombie)
        });
        let found = kill_left_by_unreaped(leader);
        kid.others = in_its_session();
        // The member, the forker and at least two of its children.
        assert!(found.unwrap() >= 4);
        until("all of it to end", || {
            kid.others = in_its_session();
            kid.others.is_empty()
        });
        assert_eq!(kill_left_by_unreaped(leader).unwrap(), 0);
    }

    #[test]
    fn a_stat_line_reads_as_stopped_only_when_stopped_or_dead() {
        let line = |state: &str| format!("12 (a b) c)) {state} 1 12 7 0 -1");
        for state in ["T", "t", "Z", "X"] {
            assert!(state_is_stopped(&line(state)), "{state}");
        }
        for state in ["R", "S", "D", "I"] {
            assert!(!state_is_stopped(&line(state)), "{state}");
        }
        assert!(!state_is_stopped("12 (x"));
    }

    #[test]
    fn kill_session_spares_a_reused_leader() {
        let kid = Kid::spawn("setsid", &["sleep", "30"]);
        let pid = kid.pid();
        until("its own session", || {
            stat(pid).is_some_and(|s| s.sid == pid)
        });
        let real = ProcId::of(pid).unwrap();
        let reused = ProcId {
            pid,
            start: real.start + 1,
        };
        assert_eq!(kill_session(reused, reused).unwrap(), Sweep::Signalled(0));
        assert_eq!(ProcId::of(pid), Some(real));
    }

    /// A session whose leader has exited and been reaped, and the two `sleep 30`s still in it.
    fn dead_leader() -> (Kid, ProcId, ProcId, ProcId) {
        let mut kid = Kid::spawn(
            "setsid",
            &["sh", "-c", "sleep 30 & echo $!; sleep 30 & echo $!"],
        );
        let mut lines = BufReader::new(kid.child.stdout.take().unwrap()).lines();
        let mut sleep = || lines.next().unwrap().unwrap().parse::<u32>().unwrap();
        kid.others = vec![sleep(), sleep()];
        let leader = ProcId {
            pid: kid.pid(),
            start: stat(kid.pid()).unwrap().start,
        };
        kid.child.wait().unwrap();
        let [first, second] = [kid.others[0], kid.others[1]].map(|pid| {
            assert_eq!(stat(pid).unwrap().sid, leader.pid);
            ProcId::of(pid).unwrap()
        });
        (kid, leader, first, second)
    }

    fn gone(id: ProcId) -> bool {
        ProcId::of(id.pid).is_none()
    }

    #[test]
    fn kill_session_sweeps_a_dead_leaders_session_while_the_agent_lives() {
        let (_kid, leader, agent, other) = dead_leader();
        assert_eq!(kill_session(leader, agent).unwrap(), Sweep::Signalled(2));
        until("both sleeps to end", || gone(agent) && gone(other));
        assert_eq!(kill_session(leader, agent).unwrap(), Sweep::Signalled(0));
    }

    #[test]
    fn kill_session_sweeps_under_a_live_leader() {
        let mut kid = Kid::spawn("setsid", &["sh", "-c", "sleep 30 & echo $!; wait"]);
        let mut line = String::new();
        BufReader::new(kid.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let sleep = ProcId::of(line.trim().parse().unwrap()).unwrap();
        kid.others.push(sleep.pid);
        let leader = ProcId::of(kid.pid()).unwrap();
        let no_agent = ProcId {
            pid: sleep.pid,
            start: sleep.start + 1,
        };
        assert_eq!(kill_session(leader, no_agent).unwrap(), Sweep::Signalled(2));
        until("the sleep to end", || gone(sleep));
        assert!(Held::open(leader)
            .unwrap()
            .is_none_or(|held| held.exited(Duration::from_secs(2)).unwrap()));
    }

    #[test]
    fn kill_session_cannot_verify_when_leader_and_agent_are_gone() {
        let (_kid, leader, agent, other) = dead_leader();
        // SAFETY: plain syscall on a process this test started.
        unsafe { libc::kill(agent.pid as libc::pid_t, libc::SIGKILL) };
        until("the agent to end", || gone(agent));
        assert_eq!(kill_session(leader, agent).unwrap(), Sweep::CannotVerify);
        assert_eq!(ProcId::of(other.pid), Some(other));
    }

    #[test]
    fn agent_in_another_session_is_no_proof() {
        let (_kid, leader, first, second) = dead_leader();
        let elsewhere = Kid::spawn("sleep", &["30"]);
        let agent = ProcId::of(elsewhere.pid()).unwrap();
        assert_eq!(kill_session(leader, agent).unwrap(), Sweep::CannotVerify);
        assert_eq!(ProcId::of(first.pid), Some(first));
        assert_eq!(ProcId::of(second.pid), Some(second));
        assert_eq!(ProcId::of(agent.pid), Some(agent));
    }

    #[test]
    fn process_of_another_session_is_spared() {
        let (_kid, leader, agent, _other) = dead_leader();
        let proof = Held::open(agent).unwrap().unwrap();
        let elsewhere = Kid::spawn("sleep", &["30"]);
        let real = ProcId::of(elsewhere.pid()).unwrap();
        assert!(!kill_member(leader.pid, real.pid, &proof).unwrap());
        assert_eq!(ProcId::of(real.pid), Some(real));
    }

    #[test]
    fn member_is_spared_once_the_proof_is_gone() {
        let (_kid, leader, agent, other) = dead_leader();
        let proof = Held::open(agent).unwrap().unwrap();
        proof.signal(libc::SIGKILL).unwrap();
        assert!(proof.exited(Duration::from_secs(2)).unwrap());
        assert!(!kill_member(leader.pid, other.pid, &proof).unwrap());
        assert_eq!(ProcId::of(other.pid), Some(other));
    }
}
