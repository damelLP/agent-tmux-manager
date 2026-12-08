//! The launcher: it detaches from whoever ran it, becomes the agent's parent, keeps the agent's input pipe open
//! and points its output at a file. An agent lives exactly as long as its launcher.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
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
    if let Some(ticket) = &spec.replacement {
        if let Err(e) = ticket.register(me) {
            return fail(&mut report, e.to_string(), 1);
        }
    }
    // `_input` is held until we exit: the pipe stays open even if the agent closes its own end.
    let (agent, _input) = match start(&spec) {
        Ok(started) => started,
        Err(error) => {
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
    wait_for_end(
        &signals,
        agent.pid as libc::pid_t,
        Duration::from_millis(spec.grace_ms),
    );
    sweep()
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

/// Steps 3 to 7: our own fds, the subreaper flag, the pipe, the agent. Returns the agent, not yet reaped, and
/// our own hold on its input pipe.
fn start(spec: &Spec) -> Result<(ProcId, File), String> {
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
    let mut command = Command::new(program);
    let stdin = input
        .try_clone()
        .map_err(|err| named("share", &spec.input, err))?;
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
    Ok((
        ProcId {
            pid: child.id(),
            start: found.start,
        },
        input,
    ))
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

/// Step 8. Returns when the agent has been reaped, or when it was asked to stop and its grace is over.
fn wait_for_end(signals: &libc::sigset_t, agent: libc::pid_t, grace: Duration) {
    let mut deadline = None;
    let mut asked = false;
    loop {
        match next_signal(signals, deadline) {
            Some(libc::SIGCHLD) => {
                if reap(agent).agent {
                    return;
                }
            }
            Some(_) if !asked => {
                // SAFETY: the agent is our child and not yet reaped, so this pid is still its own.
                unsafe { libc::kill(agent, libc::SIGTERM) };
                // A grace too long to add to the clock is no deadline: wait for the agent itself.
                deadline = Instant::now().checked_add(grace);
                asked = true;
            }
            Some(_) => {}
            None => return,
        }
    }
}

/// Takes the next pending blocked signal. `None` when `deadline` passes first, or the wait itself fails.
fn next_signal(signals: &libc::sigset_t, deadline: Option<Instant>) -> Option<i32> {
    loop {
        let signal = match deadline {
            // SAFETY: a valid set and a null siginfo, which the call allows.
            None => unsafe { libc::sigwaitinfo(signals, std::ptr::null_mut()) },
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                let limit = libc::timespec {
                    tv_sec: left.as_secs() as libc::time_t,
                    tv_nsec: left.subsec_nanos() as libc::c_long,
                };
                // SAFETY: a valid set, a null siginfo and a timespec that lives past the call.
                unsafe { libc::sigtimedwait(signals, std::ptr::null_mut(), &limit) }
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
