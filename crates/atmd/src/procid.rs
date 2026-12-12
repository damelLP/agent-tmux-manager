//! Process identity: a pid with its start time, and signalling that cannot reach a process that reused the pid.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind::NotFound, ErrorKind::PermissionDenied};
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
    parse(&String::from_utf8_lossy(
        &fs::read(format!("/proc/{pid}/stat")).ok()?,
    ))
}

/// Reads `/proc/<pid>/stat` for the pass over what a dead keeper left, where a process that cannot be read
/// must not pass for one that is gone. `None` when no process has this pid, and for one of another user that
/// this user may not read.
fn stat_or_error(pid: u32) -> io::Result<Option<Stat>> {
    match fs::read(format!("/proc/{pid}/stat")) {
        Ok(line) => Ok(parse(&String::from_utf8_lossy(&line))),
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(err) if err.kind() == NotFound => Ok(None),
        Err(err) if err.kind() == PermissionDenied => unreadable(pid, err),
        Err(err) => Err(err),
    }
}

/// What the pass makes of a process whose stat it was `denied`: `None` for one of another user, an error for
/// one of this user.
///
/// Where `/proc` lists processes but denies reading them (`hidepid=1`), this user's own process is denied too
/// once it is not dumpable. It may be below the dead keeper, and a child of it in a session of its own would
/// lead nowhere once it exits, so it must not be passed over as if it were someone else's. `atmd` takes no
/// caller of another user for the owner, so those are passed over. Where `/proc` leaves such processes out
/// altogether (`hidepid=2` or `4`), nothing is denied and this is never reached: `who` names that case.
fn unreadable(pid: u32, denied: io::Error) -> io::Result<Option<Stat>> {
    let Some(fd) = pidfd(pid)? else {
        return Ok(None);
    };
    // The start time cannot be read either. This hold is used only to ask about the process, and is dropped.
    let held = Held {
        fd,
        id: ProcId { pid, start: 0 },
    };
    let may_signal = || held.signal(0).is_ok();
    if of_another_user(real_uid(&held)?, may_signal) || held.exited(Duration::ZERO)? {
        return Ok(None);
    }
    let why = format!("cannot read process {pid} of this user: {denied}");
    Err(io::Error::new(PermissionDenied, why))
}

/// Whether a process is another user's: by its real uid, and where that cannot be had, by whether this user
/// may signal it at all. (That second answer is also "no" for a process of this user that a security module
/// shields from signals; it is only asked on kernels that cannot give the real uid of a hidden process.)
fn of_another_user(real_uid: Option<u32>, may_signal: impl FnOnce() -> bool) -> bool {
    // SAFETY: getuid takes nothing and cannot fail.
    let me = unsafe { libc::getuid() };
    real_uid.map_or_else(|| !may_signal(), |uid| uid != me)
}

/// The real uid of the held process: from its pidfd (Linux 6.13), else from `/proc`. `None` when neither
/// says, as for a process that `/proc` hides on an older kernel, and for one that is gone.
fn real_uid(held: &Held) -> io::Result<Option<u32>> {
    /// `struct pidfd_info` as first published (`PIDFD_INFO_SIZE_VER0`); the kernel fills what it is given.
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        mask: u64,
        cgroupid: u64,
        pid: u32,
        tgid: u32,
        ppid: u32,
        ruid: u32,
        rest: [u32; 8],
    }
    /// `PIDFD_GET_INFO`, which is `_IOWR(0xFF, 11, struct pidfd_info)`, for a struct of 64 bytes.
    const GET_INFO: u32 = 0xC040_FF0B;
    /// `PIDFD_INFO_CREDS`.
    const CREDS: u64 = 1 << 1;
    const _: () = assert!(std::mem::size_of::<Info>() == 64);

    let mut info = Info {
        mask: CREDS,
        ..Info::default()
    };
    // SAFETY: an owned pidfd, and a pointer to a live struct of the size the request number names.
    if unsafe { libc::ioctl(held.fd.as_raw_fd(), GET_INFO as libc::Ioctl, &mut info) } == 0 {
        return Ok((info.mask & CREDS != 0).then_some(info.ruid));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // A kernel that does not know the request. The first field of `Uid:` is the real uid.
        Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS) => {
            let status = fs::read_to_string(format!("/proc/{}/status", held.id.pid)).ok();
            let uids = status.as_deref().and_then(|status| {
                let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
                line.split_ascii_whitespace().next()?.parse().ok()
            });
            // Read by pid: it is this process's only if it is still alive after the read.
            Ok(uids.filter(|_| !held.exited(Duration::ZERO).unwrap_or(true)))
        }
        Some(libc::ESRCH) => Ok(None),
        _ => Err(err),
    }
}

/// Opens a pidfd for `pid`. `None` when no process has this pid.
fn pidfd(pid: u32) -> io::Result<Option<OwnedFd>> {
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
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as i32) }))
}

/// Fields are counted after the last `)`: the name (field 2) can hold spaces and parentheses.
pub(crate) fn parse(line: &str) -> Option<Stat> {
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

    /// Exit code (`WEXITSTATUS`) of a held process that exited normally, read via `PIDFD_GET_INFO`
    /// (`PIDFD_INFO_EXIT`, Linux 6.13+). Works for detached non-child processes as long as this
    /// `Held` pidfd was opened before exit. Returns `None` while still running, if killed by a
    /// signal, or on kernels without `PIDFD_INFO_EXIT`.
    pub fn exit_code(&self) -> Option<i32> {
        if !self.exited(Duration::ZERO).ok()? {
            return None;
        }
        const PIDFD_INFO_EXIT: u64 = 1 << 3;
        // `_IOWR(PIDFS_IOCTL_MAGIC = 0xFF, 11, PIDFD_INFO_SIZE_VER0 = 64)`
        const PIDFD_GET_INFO_VER0: libc::Ioctl =
            ((3u64 << 30) | (64u64 << 16) | (0xFFu64 << 8) | 11u64) as libc::Ioctl;
        #[repr(C)]
        struct PidfdInfoVer0 {
            mask: u64,
            cgroupid: u64,
            pid: u32,
            tgid: u32,
            ppid: u32,
            ruid: u32,
            rgid: u32,
            euid: u32,
            egid: u32,
            suid: u32,
            sgid: u32,
            fsuid: u32,
            fsgid: u32,
            exit_code: i32,
        }
        const _: () = assert!(std::mem::size_of::<PidfdInfoVer0>() == 64);
        let query = || -> Option<(u64, i32)> {
            let mut info = PidfdInfoVer0 {
                mask: PIDFD_INFO_EXIT,
                cgroupid: 0,
                pid: 0,
                tgid: 0,
                ppid: 0,
                ruid: 0,
                rgid: 0,
                euid: 0,
                egid: 0,
                suid: 0,
                sgid: 0,
                fsuid: 0,
                fsgid: 0,
                exit_code: 0,
            };
            // SAFETY: `self.fd` is a valid pidfd and `info` is a 64-byte `PIDFD_INFO_SIZE_VER0` struct.
            let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), PIDFD_GET_INFO_VER0, &mut info) };
            (rc == 0).then_some((info.mask, info.exit_code))
        };
        let (mut mask, mut status) = query()?;
        if (mask & PIDFD_INFO_EXIT) == 0 {
            // `POLLIN` fires at exit while the task is still a zombie; Linux populates
            // `PIDFD_INFO_EXIT` once reaped and signals `POLLHUP` on the pidfd.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
                let mut pfd = libc::pollfd {
                    fd: self.fd.as_raw_fd(),
                    events: 0,
                    revents: 0,
                };
                // SAFETY: `pfd` is one valid pollfd that outlives the call.
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            (mask, status) = query()?;
            if (mask & PIDFD_INFO_EXIT) == 0 {
                return None;
            }
        }
        // The kernel stores a wait(2) status in `exit_code`.
        libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status))
    }
}

/// Opens a pidfd for `pid`, THEN reads its stat. In that order the stat is of the held process, unless that
/// process has since been reaped; and then the pidfd reaches nothing, whoever has the pid now.
fn open_stat(pid: u32) -> io::Result<Option<(Held, Stat)>> {
    open_with(pid, |pid| Ok(stat(pid)))
}

/// [`open_stat`], with the stat read by `read`.
fn open_with(
    pid: u32,
    read: impl FnOnce(u32) -> io::Result<Option<Stat>>,
) -> io::Result<Option<(Held, Stat)>> {
    let Some(fd) = pidfd(pid)? else {
        return Ok(None);
    };
    let live = read(pid)?.filter(|found| !found.zombie);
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

/// One pass over `/proc`: every process with its stat.
fn scan() -> io::Result<Vec<(u32, Stat)>> {
    scan_with(|pid| Ok(stat(pid)))
}

/// [`scan`], with each stat read by `read`.
fn scan_with(read: impl Fn(u32) -> io::Result<Option<Stat>>) -> io::Result<Vec<(u32, Stat)>> {
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let pid: Option<u32> = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let Some(pid) = pid else { continue };
        if let Some(found) = read(pid)? {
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

/// One pass at ending what a session leader that died left behind: SIGKILLs the live members of its session
/// and everything below them, also what has moved to a session of its own. Returns how many it found. Only
/// `Ok(0)` means nothing is left: an error means the pass could not tell, and it has still killed what it held.
///
/// The caller is the leader's parent and has not reaped it yet. Until it does, the leader's pid, which is the
/// session's number, cannot go to another process, so a live member of that session is the leader's own.
///
/// It reads `/proc` once, and here a process that cannot be read is an error, not a gap. Every process is held
/// before it is signalled and checked again: a member by its session, one below by a parent that is held and
/// still alive. A process of another user (one that went through `sudo`, say) may be unreadable or refuse the
/// signal; it is passed over and not counted, because `atmd` takes no caller of another user for the owner.
/// One of this user that cannot be read or signalled is an error.
///
/// A process in a session of its own is found only through its parent. If the parent was gone before a pass
/// held it, the process is in no session this pass looks at and has no parent left. `who` names this case.
pub fn kill_left_by_unreaped(leader: u32) -> io::Result<usize> {
    let mut tree = HashMap::new();
    let looked = hold_left(leader, &mut tree);
    kill_held(&tree, looked)
}

/// Holds, from one scan, the live members of the dead leader's session and what is below them. Top down, so
/// that each process below a member is proven by a parent that is already held.
fn hold_left(leader: u32, tree: &mut HashMap<u32, Held>) -> io::Result<()> {
    let all = scan_with(stat_or_error)?;
    loop {
        let before = tree.len();
        for &(pid, found) in &all {
            let linked = found.sid == leader || tree.contains_key(&found.ppid);
            if found.zombie || pid == leader || tree.contains_key(&pid) || !linked {
                continue;
            }
            // Stat first, liveness second: a process still alive after its stat was read is the one the stat
            // described, and a parent still alive then is the one that started it.
            let Some((held, found)) = open_with(pid, stat_or_error)? else {
                continue;
            };
            let ours = found.sid == leader
                || match tree.get(&found.ppid) {
                    Some(parent) => !parent.exited(Duration::ZERO)?,
                    None => false,
                };
            if ours && !held.exited(Duration::ZERO)? {
                tree.insert(pid, held);
            }
        }
        if tree.len() == before {
            return Ok(());
        }
    }
}

/// SIGKILLs every process of `tree`, whether or not the look that filled it failed, and returns how many, or
/// the first error.
fn kill_held(tree: &HashMap<u32, Held>, looked: io::Result<()>) -> io::Result<usize> {
    let mut failed = looked.err();
    let mut killed = 0;
    for held in tree.values() {
        match held.signal(libc::SIGKILL) {
            Ok(()) => killed += 1,
            // Another user's is passed over. This user's own that refuses the signal is still there.
            Err(err) if err.kind() == PermissionDenied && another_users(held) => {}
            Err(err) => failed = failed.or(Some(err)),
        }
    }
    failed.map_or(Ok(killed), Err)
}

/// Whether the held process is known to be another user's, by its real uid.
fn another_users(held: &Held) -> bool {
    matches!(real_uid(held), Ok(Some(uid)) if of_another_user(Some(uid), || true))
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
    fn a_process_is_another_users_by_its_real_uid_or_else_by_refusing_a_signal() {
        // SAFETY: getuid takes nothing and cannot fail.
        let me = unsafe { libc::getuid() };
        assert!(!of_another_user(Some(me), || false));
        assert!(of_another_user(Some(me + 1), || true));
        // No real uid to be had: this user's own if it may be signalled.
        assert!(!of_another_user(None, || true));
        assert!(of_another_user(None, || false));
    }

    #[test]
    fn the_real_uid_is_read_for_this_users_process_and_for_anothers() {
        // SAFETY: getuid takes nothing and cannot fail.
        let me = unsafe { libc::getuid() };
        let kid = Kid::spawn("sleep", &["60"]);
        let held = Held::open_pid(kid.pid()).unwrap().unwrap();
        assert_eq!(real_uid(&held).unwrap(), Some(me));
        assert!(!another_users(&held));
        // Process 1 is root's on a plain machine and this user's in a box: either way what `/proc` says.
        let first = Held::open_pid(1).unwrap().unwrap();
        assert_eq!(real_uid(&first).unwrap(), Some(uid_of_the_first()));
        assert_eq!(another_users(&first), uid_of_the_first() != me);
    }

    /// The real uid of process 1, which is only ever asked about, never signalled.
    fn uid_of_the_first() -> u32 {
        let status = fs::read_to_string("/proc/1/status").unwrap();
        let uids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
        let real = uids.unwrap().split_ascii_whitespace().next().unwrap();
        real.parse().unwrap()
    }

    #[test]
    fn an_unreadable_process_of_this_user_is_an_error_and_anothers_is_passed_over() {
        // SAFETY: getuid takes nothing and cannot fail.
        let me = unsafe { libc::getuid() };
        let denied = || io::Error::from_raw_os_error(libc::EACCES);
        let mut kid = Kid::spawn("sleep", &["60"]);
        let error = unreadable(kid.pid(), denied()).unwrap_err();
        assert_eq!(error.kind(), PermissionDenied);
        let said = format!("cannot read process {} of this user", kid.pid());
        assert!(error.to_string().starts_with(&said), "{error}");
        if uid_of_the_first() != me {
            assert_eq!(unreadable(1, denied()).unwrap(), None);
        }
        // One that is gone is nobody's.
        kid.child.kill().unwrap();
        kid.child.wait().unwrap();
        assert_eq!(unreadable(kid.pid(), denied()).unwrap(), None);
    }

    #[test]
    fn a_pass_whose_look_failed_still_kills_what_it_held_and_is_an_error() {
        let mut kid = Kid::spawn("sleep", &["60"]);
        let held = Held::open_pid(kid.pid()).unwrap().unwrap();
        let tree = HashMap::from([(kid.pid(), held)]);
        let failed = Err(io::Error::from_raw_os_error(libc::EMFILE));
        let error = kill_held(&tree, failed).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        assert!(tree[&kid.pid()].exited(Duration::from_secs(60)).unwrap());
        // A look that did not fail counts what it killed; one already dead still counts, for the next pass.
        assert_eq!(kill_held(&tree, Ok(())).unwrap(), 1);
        kid.child.wait().unwrap();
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

    #[test]
    fn held_exit_code_reads_detached_non_child_exit_status() {
        use std::io::{Read, Write};

        for (exit_cmd, expected) in [("exit 77", Some(77)), ("exit 0", Some(0))] {
            let (pid_r, pid_w) = io::pipe().unwrap();
            let (go_r, mut go_w) = io::pipe().unwrap();
            // Double-fork + setsid so the target is not a child of this test process.
            let script = format!(
                "python3 -c 'import os, sys\nif os.fork() > 0: os._exit(0)\nos.setsid()\nos.write({pw}, str(os.getpid()).encode())\nos.close({pw})\nos.read({gr}, 1)\nos._exit({code})'",
                pw = pid_w.as_raw_fd(),
                gr = go_r.as_raw_fd(),
                code = exit_cmd.strip_prefix("exit ").unwrap(),
            );
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", &script]);
            let keep = [pid_w.as_raw_fd(), go_r.as_raw_fd()];
            // SAFETY: clears CLOEXEC on the two test pipe ends before exec.
            unsafe {
                std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                    for fd in keep {
                        let flags = libc::fcntl(fd, libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                        {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
            let mut spawner = cmd.spawn().unwrap();
            drop(pid_w);
            drop(go_r);
            assert!(spawner.wait().unwrap().success());

            let mut pid_str = String::new();
            let mut pid_r = pid_r;
            pid_r.read_to_string(&mut pid_str).unwrap();
            let pid: u32 = pid_str.trim().parse().unwrap();
            let held = Held::open_pid(pid).unwrap().expect("detached process live");
            go_w.write_all(b"x").unwrap();
            drop(go_w);
            assert!(held.exited(Duration::from_secs(5)).unwrap());
            assert_eq!(held.exit_code(), expected, "{exit_cmd}");
        }
    }
}
