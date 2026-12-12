//! The launcher: it detaches from whoever ran it, becomes the agent's parent, keeps the agent's input pipe open
//! and points its output at a file. An agent lives exactly as long as its launcher.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::procid::{self, ProcIdExt};
use atm_core::limits::SWEEP_LIMIT;
use atm_core::procid::ProcId;

mod ticket;
pub use ticket::Ticket;
mod watch;
pub use atm_core::sandbox::WatchLock;

/// Pre-created marker paths in `<state>/agents/<id>/` that let `atmd` distinguish a lock-detach
/// kill from a normal exit or crash (`SIGKILL` / power loss) without allocating disk space on
/// exit (`unlink` needs no free space) and across `atmd` restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockWatchMarkers {
    /// Unlinked on both normal exit and lock-detach kill; stays on `SIGKILL` / power loss.
    pub running: PathBuf,
    /// Unlinked on normal exit only (before `running`); stays on lock-detach kill (with `running`
    /// gone) and on `SIGKILL` / power loss (with `running` still present).
    pub killed: PathBuf,
}

/// Content written into each lock-watch marker at launcher start so `atmd` verifies it belongs to
/// the exiting launcher generation and ignores stale files from earlier runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockWatchMarker {
    pub launcher: ProcId,
}

/// What to launch, read as one JSON object from the launcher's stdin.
#[derive(Debug, Serialize, Deserialize)]
pub struct Spec {
    /// The agent's working folder.
    pub dir: PathBuf,
    /// The agent's command line, wrapper included.
    pub argv: Vec<String>,
    /// Direct launches inherit the owner's environment, with this daemon's state root overriding ATM_CORE_HOME.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atm_core_home: Option<PathBuf>,
    /// The FIFO that becomes the agent's stdin.
    pub input: PathBuf,
    /// The file that takes the agent's stdout and stderr.
    pub output: PathBuf,
    /// How long the agent gets between SIGTERM and SIGKILL.
    pub grace_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<Ticket>,
    /// Descriptors inherited from `atmd` that `argv` (`bwrap`) mounts. Closed once the agent has started: `bwrap`
    /// holds its own copies, and closes them before it runs the box.
    #[serde(default)]
    pub fds: Vec<i32>,
    /// Host paths whose mount points inside the box sit below a host bind (writable or read-only).
    /// When non-empty, the launcher watches their parent directories with `inotify` before spawning
    /// the agent and `SIGKILL`s the box if any watched lock detaches (or an `inotify` queue overflow
    /// cannot be verified via `/proc/<child_pid>/mountinfo`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_locks: Vec<WatchLock>,
    /// True when `argv[0]` is `bwrap` (or its test stand-in) and accepts `--info-fd` and `--block-fd`
    /// so the launcher can capture the box child's mount namespace and re-verify `watch_locks`
    /// before releasing `bwrap`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bwrap_mount_sync: bool,
    /// Where the launcher writes a [`LockKillReport`] (mode `0600`) after `SIGKILL`ing the box for
    /// a detached lock (or an unverifiable `inotify` overflow), before exiting so `atmd` can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_kill_report: Option<PathBuf>,
    /// Pre-created marker files in `<state>/agents/<id>/` used to signal a lock-detach kill even
    /// if writing `lock_kill_report` fails (disk full / quota) and across `atmd` restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_watch_markers: Option<LockWatchMarkers>,
}

/// Written atomically by `atm-launcher` after killing a box whose watched read-only lock detached
/// (or whose `inotify` queue overflow could not be verified), so `atmd` can notify the owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockKillReport {
    /// The launcher process that killed the box, verified against the agent record so a stale
    /// report from an earlier run is never attributed to a new run.
    pub launcher: ProcId,
    /// The host file or directory that was replaced or lost, when a specific path triggered the kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Human-readable description of what tripped the lock watch.
    pub reason: String,
}

/// The launcher's one line of reply on its stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    Started { launcher: ProcId, agent: ProcId },
    Failed { error: String },
}

/// Runs the launcher and returns its exit code. The order of the steps is the design.
pub fn run() -> i32 {
    let spec = match read_spec() {
        Ok(spec) => spec,
        Err(error) => return fail(&mut io::stdout(), error, 2),
    };
    // Only what `atmd` handed over for the box may reach it. A descriptor some caller leaked into `atmd`, and so
    // into us, would otherwise pass through `bwrap` into the box: a handle on a file the box cannot see.
    if let Err(error) = pass_on_only(&spec.fds) {
        return fail(&mut io::stdout(), error, 1);
    }
    // SAFETY: no thread has been started, so the child is a whole copy of this process.
    match unsafe { libc::fork() } {
        -1 => {
            return fail(
                &mut io::stdout(),
                format!("cannot fork: {}", io::Error::last_os_error()),
                1,
            )
        }
        0 => {}
        // Whoever ran us sees an exit at once; the child goes on alone.
        _ => return 0,
    }
    // SAFETY: setsid takes nothing. A fresh fork is never a group leader, so it cannot fail.
    unsafe { libc::setsid() };
    // The report goes where our stdout pointed. Close-on-exec, so the agent never holds the caller's pipe.
    let mut report = match io::stdout().as_fd().try_clone_to_owned() {
        Ok(fd) => File::from(fd),
        Err(err) => {
            return fail(
                &mut io::stdout(),
                format!("cannot keep the report pipe: {err}"),
                1,
            )
        }
    };
    // Read before the agent exists, so failing here leaves nothing running.
    let Some(me) = ProcId::me() else {
        return fail(&mut report, "cannot read own /proc stat".to_string(), 1);
    };
    let signals = block_signals();
    let sig_fd = match open_signalfd(&signals) {
        Ok(fd) => fd,
        Err(error) => return fail(&mut report, error, 1),
    };
    if let Some(ticket) = &spec.replacement {
        if let Err(e) = ticket.register(me) {
            return fail(&mut report, e.to_string(), 1);
        }
    }
    let watch = match watch::LockWatch::arm(&spec.watch_locks) {
        Ok(watch) => watch,
        Err(error) => return fail(&mut report, error, 1),
    };
    // Pre-create both markers before spawning the box so a lock-detach kill needs zero free disk
    // space on exit (it only unlinks `running`, leaving `killed` in place).
    let active_markers = if watch.is_some() {
        if let Some(markers) = &spec.lock_watch_markers {
            if let Err(error) = create_lock_watch_markers(markers, me) {
                return fail(&mut report, error, 1);
            }
            Some(markers)
        } else {
            None
        }
    } else {
        None
    };
    // `_input` is held until we exit: the pipe stays open even if the agent closes its own end.
    let (agent, _input, watch_active, box_ns) = match start(&spec, watch.as_ref()) {
        Ok(started) => started,
        Err(error) => {
            if let Some(markers) = active_markers {
                remove_markers_normal(markers);
            }
            let code = fail(&mut report, error, 1);
            sweep();
            return code;
        }
    };
    let started = Report::Started {
        launcher: me,
        agent,
    };
    let _ = writeln!(
        report,
        "{}",
        serde_json::to_string(&started).unwrap_or_default()
    );
    drop(report);
    let end = wait_for_end(
        &sig_fd,
        watch_active.then_some(watch.as_ref()).flatten(),
        box_ns.as_ref(),
        agent.pid as libc::pid_t,
        Duration::from_millis(spec.grace_ms),
    );
    // Finalize lock-detach state before `sweep()` (and fsync both the report and agent folder) so
    // a power cut during `sweep()` does not lose the lock kill; `atmd` only inspects these files
    // after this launcher exits.
    match end {
        EndReason::LockDetach(detach) => {
            if let Some(report_path) = &spec.lock_kill_report {
                let _ = write_private_json(
                    report_path,
                    &LockKillReport {
                        launcher: me,
                        path: detach.path().map(Path::to_path_buf),
                        reason: detach.to_string(),
                    },
                    true,
                );
            }
            if let Some(markers) = active_markers {
                // Ensure `killed` is durable, then unlink only `running` (needs zero free space)
                // and fsync the agent folder, leaving `killed` behind.
                sync_file(&markers.killed);
                let _ = std::fs::remove_file(&markers.running);
                sync_parent_dir(&markers.running);
            }
            let _ = sweep();
            1
        }
        EndReason::Normal => {
            let code = sweep();
            if let Some(markers) = active_markers {
                remove_markers_normal(markers);
            }
            code
        }
    }
}

fn read_spec() -> Result<Spec, String> {
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read the spec: {err}"))?;
    let spec: Spec = serde_json::from_str(&text).map_err(|err| format!("bad spec: {err}"))?;
    if spec.argv.is_empty() {
        return Err("bad spec: argv is empty".to_string());
    }
    Ok(spec)
}

/// Writes a `Failed` report and hands back the exit code.
fn fail(to: &mut impl Write, error: String, code: i32) -> i32 {
    let _ = writeln!(
        to,
        "{}",
        serde_json::to_string(&Report::Failed { error }).unwrap_or_default()
    );
    code
}

/// Blocks the signals the launcher waits for, so they stay pending until it asks, and returns the set.
fn block_signals() -> libc::sigset_t {
    // SAFETY: the set is initialised by sigemptyset before any other use, and all pointers are to it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            libc::sigaddset(&mut set, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

#[derive(Deserialize)]
struct BwrapInfo {
    #[serde(rename = "child-pid")]
    child_pid: Option<u32>,
    #[serde(rename = "mnt-namespace")]
    mnt_namespace: Option<u64>,
}

/// Steps 3 to 7: our own fds, the subreaper flag, the pipe, the agent, and (when watching a `bwrap`
/// box) the post-mount `(dev, ino)` handshake via `--info-fd` and `--block-fd`. Returns the agent,
/// not yet reaped, our hold on its input pipe, whether the runtime lock watch should stay active,
/// and (when `bwrap --info-fd` reported `child-pid` and `mnt-namespace`) the box child mount-ns
/// identity for verifying `/proc/<child_pid>/mountinfo` after an `IN_Q_OVERFLOW`.
fn start(
    spec: &Spec,
    watch: Option<&watch::LockWatch>,
) -> Result<(ProcId, File, bool, Option<watch::BoxMountNs>), String> {
    let named = |what: &str, path: &Path, err: io::Error| {
        format!("cannot {what} {}: {err}", path.display())
    };
    let null = File::open("/dev/null").map_err(|err| named("open", Path::new("/dev/null"), err))?;
    let output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_APPEND)
        .mode(0o600)
        .open(&spec.output)
        .map_err(|err| named("open", &spec.output, err))?;
    for (from, to) in [(&null, 0), (&output, 1), (&output, 2)] {
        // SAFETY: dup2 on a descriptor we own and a standard one; it touches no memory.
        if unsafe { libc::dup2(from.as_raw_fd(), to) } < 0 {
            return Err(format!(
                "cannot redirect fd {to}: {}",
                io::Error::last_os_error()
            ));
        }
    }
    // Orphans below us are re-parented to us, so "no children left" means nothing is left.
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
        return Err(format!(
            "cannot become a subreaper: {}",
            io::Error::last_os_error()
        ));
    }

    let input = open_pipe(&spec.input)?;

    let launcher = std::process::id() as libc::pid_t;
    let Some((program, args)) = spec.argv.split_first() else {
        return Err("the spec has an empty argv".to_owned());
    };
    if let Some(w) = watch.filter(|_| !spec.bwrap_mount_sync) {
        w.drain_check()
            .and_then(|_| w.verify_all())
            .map_err(|detach| format!("locked path detached before start: {detach}"))?;
    }
    let sync = if watch.is_some() && spec.bwrap_mount_sync {
        let (info_r, info_w) =
            io::pipe().map_err(|err| format!("cannot open bwrap info pipe: {err}"))?;
        let (block_r, block_w) =
            io::pipe().map_err(|err| format!("cannot open bwrap block pipe: {err}"))?;
        let info_w = above_stdio(OwnedFd::from(info_w))
            .map_err(|err| format!("cannot keep bwrap info pipe: {err}"))?;
        let block_r = above_stdio(OwnedFd::from(block_r))
            .map_err(|err| format!("cannot keep bwrap block pipe: {err}"))?;
        Some((info_r, info_w, block_r, block_w))
    } else {
        None
    };

    let mut command = Command::new(program);
    let stdin = input
        .try_clone()
        .map_err(|err| named("share", &spec.input, err))?;
    let sync_fds = sync
        .as_ref()
        .map(|(_, info_w, block_r, _)| (info_w.as_raw_fd(), block_r.as_raw_fd()));
    if let Some((info_w_fd, block_r_fd)) = sync_fds {
        command
            .arg("--info-fd")
            .arg(info_w_fd.to_string())
            .arg("--block-fd")
            .arg(block_r_fd.to_string());
    }
    command.args(args).current_dir(&spec.dir).stdin(stdin);
    if let Some(root) = &spec.atm_core_home {
        command.env("ATM_CORE_HOME", root);
    }
    // SAFETY: the closure runs in the forked child before exec and makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            if let Some((info_w_fd, block_r_fd)) = sync_fds {
                for fd in [info_w_fd, block_r_fd] {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The launcher died before the line above took effect: nobody would ever stop this agent.
            if libc::getppid() != launcher {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|err| format!("cannot run {program}: {err}"))?;
    for &fd in &spec.fds {
        // SAFETY: `atmd` handed these descriptors to us for the agent alone, and nothing here uses them.
        unsafe { libc::close(fd) };
    }
    // Not `ProcId::of`: an agent that has already exited is an unreaped zombie and still has a start time.
    let found = procid::stat(child.id()).ok_or("cannot read the agent's start time")?;
    let agent = ProcId {
        pid: child.id(),
        start: found.start,
    };

    let Some((info_r, info_w, block_r, mut block_w)) = sync else {
        return Ok((agent, input, watch.is_some(), None));
    };
    // Drop the child's pipe ends so `info_r` reaches EOF as soon as `bwrap` finishes mounting or exits.
    drop(info_w);
    drop(block_r);

    const INFO_LIMIT: u64 = 16 * 1024;
    let mut info = Vec::new();
    if let Err(err) = info_r.take(INFO_LIMIT + 1).read_to_end(&mut info) {
        // SAFETY: `child` is our unreaped child process.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
        drop(block_w);
        return Err(format!("cannot read bwrap mount info: {err}"));
    }
    if info.len() as u64 > INFO_LIMIT {
        // SAFETY: `child` is our unreaped child process.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
        drop(block_w);
        return Err("bwrap --info-fd output exceeded limit".to_owned());
    }
    if info.is_empty() {
        // `bwrap` exited (or failed) before finishing mounts and writing `--info-fd`. Keep `Report::Started`
        // so `atmd` preserves `spec.output` (e.g. `bwrap`'s stderr) and reports the immediate exit, while
        // ensuring nothing that merely closed `--info-fd` can continue running.
        drop(block_w);
        // SAFETY: `child` is our unreaped child process (or zombie, where SIGKILL is a no-op).
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
        return Ok((agent, input, false, None));
    }
    let parsed_info: BwrapInfo = match serde_json::from_slice(&info) {
        Ok(parsed) => parsed,
        Err(err) => {
            // SAFETY: `child` is our unreaped child process.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
            drop(block_w);
            return Err(format!("invalid bwrap --info-fd JSON: {err}"));
        }
    };
    let box_ns = match (parsed_info.child_pid, parsed_info.mnt_namespace) {
        (Some(child_pid), Some(mnt_namespace)) => {
            let Some(child_stat) = procid::stat(child_pid) else {
                // SAFETY: `child` is our unreaped child process.
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
                drop(block_w);
                return Err("cannot read boxed child start time from /proc".to_owned());
            };
            Some(watch::BoxMountNs {
                child: ProcId {
                    pid: child_pid,
                    start: child_stat.start,
                },
                mnt_namespace,
            })
        }
        _ => None,
    };
    if let Some(w) = watch {
        // Captured: bubblewrap 0.13.1 on Linux 7.3, 2026-12-12 — `--info-fd` is written and
        // `--block-fd` pauses before `bwrap` runs `setup_newroot()`. Re-verifying host `(dev, ino)`
        // here closes the `[prepare .. arm]` gap before mounts start, while the already-armed
        // `inotify` watch catches any detach during `setup_newroot()` and runtime (using `box_ns`
        // to inspect `/proc/<child_pid>/mountinfo` if the queue overflows once running).
        if let Err(detach) = w.drain_check().and_then(|_| w.verify_all()) {
            // Kill `bwrap` while it is still blocked on `--block-fd` so the boxed command never execs.
            // SAFETY: `child` is our unreaped child process.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
            drop(block_w);
            return Err(format!(
                "locked path detached during sandbox startup: {detach}"
            ));
        }
    }
    if let Err(err) = block_w.write_all(b"\n") {
        if err.kind() != io::ErrorKind::BrokenPipe {
            // SAFETY: `child` is our unreaped child process.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
            drop(block_w);
            return Err(format!("cannot release bwrap after mount check: {err}"));
        }
    }
    drop(block_w);
    Ok((agent, input, true, box_ns))
}

fn above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        Ok(fd)
    } else {
        // `try_clone` uses `F_DUPFD_CLOEXEC` from fd 3.
        fd.try_clone()
    }
}

fn open_signalfd(signals: &libc::sigset_t) -> Result<OwnedFd, String> {
    // SAFETY: `signals` was initialized by `block_signals()`.
    let raw = unsafe { libc::signalfd(-1, signals, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
    if raw < 0 {
        return Err(format!(
            "cannot open signalfd: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw` is a fresh descriptor returned by `signalfd`.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Lets `command` inherit only stdio and `fds`. Leave the flags unchanged in `atmd`, which may start
/// other processes from other threads meanwhile.
pub fn inherit(command: &mut Command, fds: Vec<RawFd>) {
    // SAFETY: the closure runs in the forked child before exec. The calls only set descriptor flags,
    // and `fds` was allocated before the fork. CLOEXEC keeps Rust's exec-error pipe open until exec.
    unsafe {
        command.pre_exec(move || {
            if libc::close_range(
                3,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            for &fd in &fds {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// Marks every descriptor above stderr close-on-exec, then clears the mark on `fds`, the ones `argv` (`bwrap`)
/// must inherit. Runs before the fork, while this process has one thread.
fn pass_on_only(fds: &[i32]) -> Result<(), String> {
    // SAFETY: close_range with CLOSE_RANGE_CLOEXEC closes nothing; it only sets a flag on descriptors we hold.
    let marked = unsafe {
        libc::close_range(
            3,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
        )
    };
    if marked != 0 {
        let error = io::Error::last_os_error();
        return Err(format!(
            "cannot mark inherited descriptors close-on-exec: {error}"
        ));
    }
    for &fd in fds {
        // SAFETY: fcntl reads and sets one descriptor's flags; a number we do not hold fails with EBADF.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        // SAFETY: as above.
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
            let error = io::Error::last_os_error();
            return Err(format!("cannot pass descriptor {fd} on: {error}"));
        }
    }
    Ok(())
}

/// Makes the FIFO if it is missing and opens it for reading and writing, so it never reports end of input.
fn open_pipe(path: &Path) -> Result<File, String> {
    let named = |what: &str, err: io::Error| format!("cannot {what} {}: {err}", path.display());
    let c_path =
        CString::new(path.as_os_str().as_bytes()).map_err(|err| named("name", err.into()))?;
    // SAFETY: `c_path` is a valid C string for the length of the call.
    if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(named("make the pipe", err));
        }
    }
    let pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| named("open", err))?;
    match pipe.metadata() {
        Ok(found) if found.file_type().is_fifo() => Ok(pipe),
        Ok(_) => Err(format!("{} is not a pipe", path.display())),
        Err(err) => Err(named("check", err)),
    }
}

fn create_lock_watch_markers(markers: &LockWatchMarkers, launcher: ProcId) -> Result<(), String> {
    let payload = LockWatchMarker { launcher };
    write_private_json(&markers.running, &payload, false)
        .map_err(|err| format!("cannot create {}: {err}", markers.running.display()))?;
    if let Err(err) = write_private_json(&markers.killed, &payload, false) {
        let _ = std::fs::remove_file(&markers.running);
        return Err(format!("cannot create {}: {err}", markers.killed.display()));
    }
    Ok(())
}

/// Unlinks `killed` first, then `running`, so an abrupt `SIGKILL` or power cut between the two
/// unlinks can never leave the lock-kill state (`killed` present without `running`). If removing
/// `killed` fails with anything other than `NotFound`, keeps `running` so the exit reads as a
/// crash rather than a false lock kill.
fn remove_markers_normal(markers: &LockWatchMarkers) {
    match std::fs::remove_file(&markers.killed) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    let _ = std::fs::remove_file(&markers.running);
}

fn sync_file(path: &Path) {
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        let _ = file.sync_all();
    }
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

fn write_private_json<T: Serialize>(path: &Path, value: &T, sync: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    let mut tmp_name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing file name"))?
        .to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)?;
    if let Err(err) = file.write_all(&bytes) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if sync {
        if let Err(err) = file.sync_all() {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if sync {
        sync_parent_dir(path);
    }
    Ok(())
}

enum EndReason {
    Normal,
    LockDetach(watch::Detach),
}

/// Step 8. Returns when the agent has been reaped, when it was asked to stop and its grace is over,
/// or immediately after `SIGKILL`ing the agent when a watched sandbox lock detaches (or an `inotify`
/// queue overflow cannot be verified via `/proc/<child_pid>/mountinfo`).
fn wait_for_end(
    sig_fd: &OwnedFd,
    watch: Option<&watch::LockWatch>,
    box_ns: Option<&watch::BoxMountNs>,
    agent: libc::pid_t,
    grace: Duration,
) -> EndReason {
    let mut deadline: Option<Instant> = None;
    let mut asked = false;
    loop {
        if let Some(w) = watch {
            if let Err(detach) = w.check_events(box_ns) {
                // SAFETY: the agent is our unreaped child, so this pid is still its own.
                unsafe { libc::kill(agent, libc::SIGKILL) };
                return EndReason::LockDetach(detach);
            }
        }
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(limit) => {
                let left = limit.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return EndReason::Normal;
                }
                left.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int
            }
        };
        let mut fds = [
            libc::pollfd {
                fd: sig_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch.map_or(-1, watch::LockWatch::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if watch.is_some() { 2 } else { 1 };
        // SAFETY: `fds` has at least `nfds` initialized `pollfd` entries.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if watch.is_some() {
                // SAFETY: the agent is our unreaped child, so this pid is still its own.
                unsafe { libc::kill(agent, libc::SIGKILL) };
                return EndReason::LockDetach(watch::Detach::WatchError(format!(
                    "poll failed: {err}"
                )));
            }
            return EndReason::Normal;
        }
        if ready == 0 {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                return EndReason::Normal;
            }
            continue;
        }
        let [sig_pfd, watch_pfd] = fds;
        // Check lock events BEFORE `SIGCHLD`: if a box saw a detached file and exited right away,
        // we still report the detach rather than treating it as a normal exit.
        if let Some(w) = watch {
            if watch_pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                // SAFETY: the agent is our unreaped child, so this pid is still its own.
                unsafe { libc::kill(agent, libc::SIGKILL) };
                return EndReason::LockDetach(watch::Detach::WatchError(format!(
                    "inotify poll error ({:#x})",
                    watch_pfd.revents
                )));
            }
            if watch_pfd.revents & libc::POLLIN != 0 {
                if let Err(detach) = w.check_events(box_ns) {
                    // SAFETY: the agent is our unreaped child, so this pid is still its own.
                    unsafe { libc::kill(agent, libc::SIGKILL) };
                    return EndReason::LockDetach(detach);
                }
            }
        }
        if sig_pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return EndReason::Normal;
        }
        if sig_pfd.revents & libc::POLLIN != 0 {
            loop {
                match read_signal(sig_fd) {
                    Ok(Some(signo)) if signo == libc::SIGCHLD as u32 => {
                        if reap(agent).agent {
                            return EndReason::Normal;
                        }
                    }
                    Ok(Some(_)) if !asked => {
                        // SAFETY: the agent is our child and not yet reaped, so this pid is still its own.
                        unsafe { libc::kill(agent, libc::SIGTERM) };
                        // A grace too long to add to the clock is no deadline: wait for the agent itself.
                        deadline = Instant::now().checked_add(grace);
                        asked = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return EndReason::Normal,
                }
            }
        }
    }
}

/// Reads one pending signal from `sig_fd` without blocking. `Ok(None)` when drained (`EAGAIN`).
fn read_signal(sig_fd: &OwnedFd) -> io::Result<Option<u32>> {
    // SAFETY: `signalfd_siginfo` is a plain C struct; zero-initialization is valid.
    let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::signalfd_siginfo>();
    loop {
        // SAFETY: `sig_fd` is a valid non-blocking signalfd and `info` has `size` writable bytes.
        let n = unsafe {
            libc::read(
                sig_fd.as_raw_fd(),
                (&mut info as *mut libc::signalfd_siginfo).cast(),
                size,
            )
        };
        if n == size as isize {
            return Ok(Some(info.ssi_signo));
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(err);
        }
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("short read from signalfd ({n} bytes)"),
        ));
    }
}

struct Reaped {
    /// The agent was among the children reaped.
    agent: bool,
    /// Some child is still running.
    children_left: bool,
}

/// Reaps every child that has exited, without waiting.
fn reap(agent: libc::pid_t) -> Reaped {
    let mut reaped = Reaped {
        agent: false,
        children_left: false,
    };
    loop {
        // SAFETY: waitpid with a null status pointer, which it allows.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            0 => {
                reaped.children_left = true;
                return reaped;
            }
            pid if pid > 0 => reaped.agent |= pid == agent,
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return reaped,
        }
    }
}

/// Step 9. Kills everything below us until no child is left. Returns the exit code.
fn sweep() -> i32 {
    let limit = Instant::now() + SWEEP_LIMIT;
    loop {
        procid::kill_tree(std::process::id());
        if !reap(0).children_left {
            return 0;
        }
        if Instant::now() >= limit {
            return 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Asks the kernel to let `pipe` hold `size` bytes. Fails when `size` is too big for this user.
pub fn set_pipe_size(pipe: &impl AsRawFd, size: usize) -> io::Result<()> {
    let size = libc::c_int::try_from(size).map_err(io::Error::other)?;
    // SAFETY: fcntl with an open descriptor and an integer argument; it touches no memory of ours.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETPIPE_SZ, size) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How many bytes `pipe` holds when full.
pub fn pipe_size(pipe: &impl AsRawFd) -> io::Result<usize> {
    // SAFETY: fcntl with an open descriptor and no argument; it touches no memory of ours.
    let size = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETPIPE_SZ) };
    usize::try_from(size).map_err(|_| io::Error::last_os_error())
}

/// How many bytes wait in `pipe` to be read.
pub fn pipe_unread(pipe: &impl AsRawFd) -> io::Result<usize> {
    let mut unread: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int, and `unread` is a c_int that outlives the call.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut unread) } < 0 {
        return Err(io::Error::last_os_error());
    }
    usize::try_from(unread).map_err(io::Error::other)
}

/// The kernel's page size: a pipe keeps its data in slots of this size.
pub fn page_size() -> usize {
    // SAFETY: sysconf takes an integer and touches no memory of ours.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).unwrap_or(4096)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn remove_markers_normal_keeps_running_when_killed_unlink_fails() {
        let dir = tempfile::tempdir().unwrap();
        let markers = LockWatchMarkers {
            running: dir.path().join("lock-watch.running"),
            killed: dir.path().join("lock-watch.killed"),
        };

        // 1. Normal case: both markers exist and both are removed.
        std::fs::write(&markers.running, "{}").unwrap();
        std::fs::write(&markers.killed, "{}").unwrap();
        remove_markers_normal(&markers);
        assert!(!markers.killed.exists() && !markers.running.exists());

        // 2. `killed` already absent (`NotFound`): `running` is still removed.
        std::fs::write(&markers.running, "{}").unwrap();
        remove_markers_normal(&markers);
        assert!(!markers.running.exists());

        // 3. Removing `killed` fails with a non-NotFound error (EISDIR on every uid):
        //    `running` must stay so the exit reads as a crash rather than a false lock kill.
        std::fs::write(&markers.running, "{}").unwrap();
        std::fs::create_dir_all(markers.killed.join("occupied")).unwrap();
        remove_markers_normal(&markers);
        assert!(markers.killed.exists());
        assert!(
            markers.running.is_file(),
            "running marker must be kept if unlinking killed marker fails"
        );
    }
}
