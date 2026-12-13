//! Runs a scheduled plain command as a direct child of atmd, never as an agent. A boxed
//! check's descendants can make a few read-only requests on behalf of its seat.

use super::{
    isolation::{known_logins, Check, Job, Ready},
    Daemon,
};
use crate::{launcher, seats::SeatStore};
use atm_core::{
    id::SeatName,
    message::{CheckExit, CheckResult},
};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::{
    fd::{AsRawFd, OwnedFd},
    unix::{
        fs::DirBuilderExt,
        process::{CommandExt, ExitStatusExt},
    },
};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub(super) const MAX_RUNNING: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub(super) struct CheckCaller {
    pub seat: SeatName,
    pub can_read_usage: bool,
}

/// The bwrap children started by this daemon, keyed by (pid, start time).
#[derive(Default)]
pub(super) struct RunningChecks(Mutex<HashMap<(u32, u64), CheckCaller>>);

impl RunningChecks {
    pub(super) fn snapshot(&self) -> HashMap<(u32, u64), CheckCaller> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn spawn(
        &self,
        command: &mut Command,
        caller: CheckCaller,
    ) -> io::Result<(Registration<'_>, ChildGroup)> {
        // Identification takes its snapshot after connection. Hold this lock across spawn so
        // even a client that connects before spawn returns must see the registered identity.
        let mut checks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let child = ChildGroup::spawn(command)?;
        let pid = child
            .0
            .as_ref()
            .ok_or_else(|| io::Error::other("no check child"))?
            .id();
        // An immediately exited child has not been reaped, so even a zombie is still this PID.
        let stat = crate::procid::stat(pid)
            .ok_or_else(|| io::Error::other("cannot identify check child"))?;
        let key = (pid, stat.start);
        checks.insert(key, caller);
        Ok((Registration { checks: self, key }, child))
    }
}

struct Registration<'a> {
    checks: &'a RunningChecks,
    key: (u32, u64),
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.checks
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

pub(super) fn run(daemon: &Daemon, seat: &str, command: String) -> CheckResult {
    run_seat(daemon, seat, command).unwrap_or_else(CheckResult::unavailable)
}

fn run_seat(daemon: &Daemon, seat: &str, command: String) -> Result<CheckResult, String> {
    let c = daemon.config();
    let seat: SeatName = seat.parse().map_err(|_| "invalid seat name")?;
    let seats = SeatStore::new(c.paths.clone());
    let (dir, sandbox, known_logins, can_read_usage) = {
        let _tree = daemon.lock_seat_tree();
        // Loading the config verifies the seat folder isn't a link. The tree lock keeps seat
        // changes through the daemon out until both local directories have been checked.
        let cfg = seats
            .load_config(&seat)
            .map_err(|_| "cannot read the seat's config")?;
        let dir = cfg.dir.ok_or("the seat has no working folder")?;
        let known_logins = known_logins(daemon, &seats)?;
        ensure_check_folder(&c.paths.seat_notes(&seat))
            .map_err(|_| "the seat's notes folder is not usable")?;
        ensure_check_folder(&c.paths.seat_skills(&seat))
            .map_err(|_| "the seat's skills folder is not usable")?;
        (dir, cfg.sandbox, known_logins, cfg.manage)
    };
    let job = Job::Check(Check {
        seat: seat.clone(),
        dir,
        config: sandbox,
        known_logins,
        command,
    });
    let ready = c
        .isolation
        .prepare(daemon, job)
        .map_err(|err| err.message)?;
    let result = if ready.boxed() {
        run_boxed(
            ready,
            TIMEOUT,
            &daemon.checks,
            CheckCaller {
                seat,
                can_read_usage,
            },
        )
    } else {
        run_direct(ready, TIMEOUT)
    };
    result.map_err(Into::into)
}

/// Create the leaf only. An existing file or link is never followed, rewritten or chmod'ed.
fn ensure_check_folder(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(io::ErrorKind::NotADirectory.into())
            }
        }
        Err(e) => Err(e),
    }
}

fn run_boxed(
    prepared: Ready,
    timeout: Duration,
    checks: &RunningChecks,
    caller: CheckCaller,
) -> Result<CheckResult, &'static str> {
    let (status_in, status_out) = io::pipe().map_err(|_| "cannot open the check's status pipe")?;
    let status_out = OwnedFd::from(status_out);
    let status_out = if status_out.as_raw_fd() > 2 {
        status_out
    } else {
        status_out
            .try_clone()
            .map_err(|_| "cannot open the check's status pipe")?
    };
    let (program, args) = prepared
        .argv
        .split_first()
        .ok_or("cannot start the check box")?;
    let mut command = Command::new(program);
    command
        .arg("--json-status-fd")
        .arg(status_out.as_raw_fd().to_string())
        .args(args);
    launcher::inherit(
        &mut command,
        prepared
            .fds
            .iter()
            .chain([&status_out])
            .map(AsRawFd::as_raw_fd)
            .collect(),
    );
    // Keep the registration until the child has been reaped (capture also reaps on error).
    let (_registration, child) = checks
        .spawn(&mut command, caller)
        .map_err(|_| "cannot start the check box")?;
    drop((prepared, status_out));
    child
        .capture(Some(OwnedFd::from(status_in)), timeout)
        .map_err(|_| "cannot read the check's result")
}

/// No box: the command is atmd's own child, in the seat's folder, with stdio and nothing else of atmd's.
fn run_direct(prepared: Ready, timeout: Duration) -> Result<CheckResult, &'static str> {
    let (program, args) = prepared
        .argv
        .split_first()
        .ok_or("cannot start the check")?;
    let mut command = Command::new(program);
    command.args(args).current_dir(&prepared.dir);
    launcher::inherit(&mut command, Vec::new());
    let child = ChildGroup::spawn(&mut command).map_err(|_| "cannot start the check")?;
    child
        .capture(None, timeout)
        .map_err(|_| "cannot read the check's result")
}

/// Capture a local helper using the same bounded pipes and process cleanup as a schedule check,
/// but return the exact stdout bytes rather than replacing invalid UTF-8 in them.
pub(super) fn helper_stdout(command: &mut Command, deadline: Instant) -> io::Result<HelperOutput> {
    if Instant::now() >= deadline {
        return Ok(HelperOutput::TimedOut);
    }
    let (output, status) = ChildGroup::spawn(command)?.capture_until(None, deadline)?;
    Ok(match status {
        None => HelperOutput::TimedOut,
        Some(status) if !status.success() => HelperOutput::Failed(status),
        Some(_) if output.out_cut => HelperOutput::Truncated,
        Some(_) => HelperOutput::Complete(output.out),
    })
}

pub(super) enum HelperOutput {
    TimedOut,
    Failed(ExitStatus),
    Truncated,
    Complete(Vec<u8>),
}

/// Holds the leader until the pipes are drained or until the entire group has been killed. Its
/// PID (and therefore the group's ID) isn't recycled before `wait` reaps it. In a box the group is
/// bwrap, and the box's pid namespace dies with it; without one, a process that left the group lives on.
struct ChildGroup(Option<Child>);

impl ChildGroup {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map(|child| Self(Some(child)))
    }

    /// `status_pipe` is bwrap's; without one the leader is the command and its exit is the result.
    fn capture(self, status_pipe: Option<OwnedFd>, timeout: Duration) -> io::Result<CheckResult> {
        let boxed = status_pipe.is_some();
        let (output, status) = self.capture_until(status_pipe, Instant::now() + timeout)?;
        Ok(output.result(status, boxed))
    }

    fn capture_until(
        mut self,
        status_pipe: Option<OwnedFd>,
        deadline: Instant,
    ) -> io::Result<(Captured, Option<ExitStatus>)> {
        let child = self
            .0
            .as_mut()
            .ok_or_else(|| io::Error::other("no check child"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no check stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("no check stderr pipe"))?;
        let mut pipes = [
            Some(OwnedFd::from(stdout)),
            Some(OwnedFd::from(stderr)),
            status_pipe,
        ]
        .map(|fd| fd.map(File::from));
        for pipe in pipes.iter().flatten() {
            make_nonblocking(pipe.as_raw_fd())?;
        }
        let mut output = Captured::default();
        let mut buf = [0; 4096];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Drop kills the group and reaps the leader before another check can take its slot.
                return Ok((output, None));
            }
            let mut fds = pipes.each_ref().map(|p| libc::pollfd {
                fd: p.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            });
            let delay = if pipes.iter().all(Option::is_none) {
                if let Some(status) = child.try_wait()? {
                    self.0.take();
                    return Ok((output, Some(status)));
                }
                remaining.min(Duration::from_millis(10))
            } else {
                remaining
            };
            // SAFETY: fds is a writable array of three pollfd values, alive for the entire syscall.
            let rc = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    delay.as_millis().max(1) as i32,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            // One read per pipe per iteration, even on a flood, to keep the deadline and drain both fairly.
            for (idx, (poll, pipe)) in fds.iter().zip(&mut pipes).enumerate() {
                let Some(reader) = pipe.as_mut().filter(|_| poll.revents != 0) else {
                    continue;
                };
                match reader.read(&mut buf) {
                    Ok(0) => {
                        pipe.take();
                    }
                    Ok(n) => {
                        let bytes = buf
                            .get(..n)
                            .ok_or_else(|| io::Error::other("invalid pipe read length"))?;
                        output.push(idx, bytes);
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // SAFETY: Command sets the process group to the child's PID, which has not been reaped.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

fn make_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: fd belongs to a live pipe read end; fcntl uses no pointers for these operations.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Default)]
struct Captured {
    out: Vec<u8>,
    err: Vec<u8>,
    status: Vec<u8>,
    out_cut: bool,
    err_cut: bool,
}

impl Captured {
    fn push(&mut self, pipe: usize, bytes: &[u8]) {
        match pipe {
            0 => {
                self.out_cut |= append(&mut self.out, bytes, OUTPUT_LIMIT);
                let left = OUTPUT_LIMIT - self.out.len();
                if self.err.len() > left {
                    self.err.truncate(left);
                    self.err_cut = true;
                }
            }
            1 => self.err_cut |= append(&mut self.err, bytes, OUTPUT_LIMIT - self.out.len()),
            _ => {
                append(&mut self.status, bytes, 4096);
            }
        }
    }

    fn result(self, status: Option<ExitStatus>, boxed: bool) -> CheckResult {
        // Bubblewrap 0.13.1 writes an exit-code record only once the boxed command has run.
        // A setup failure can mention private login mount paths in stderr; never send those errors.
        let block = self
            .status
            .split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok());
        let exit = match status {
            None => CheckExit::TimedOut,
            // Killed by a signal: the code a shell gives it.
            Some(status) if !boxed => CheckExit::Exited {
                code: status
                    .code()
                    .or(status.signal().map(|signal| 128 + signal))
                    .unwrap_or(-1),
            },
            Some(_) => match block
                .filter_map(|v| v.get("exit-code")?.as_i64()?.try_into().ok())
                .next()
            {
                Some(code) => CheckExit::Exited { code },
                None => {
                    return CheckResult::unavailable(
                        "bubblewrap failed to set up the check's mounts or namespaces",
                    )
                }
            },
        };
        let (stdout, out_cut) = text(&self.out, OUTPUT_LIMIT);
        // A timeout may have happened during setup, before Bubblewrap reported a command exit.
        let (stderr, err_cut) = if matches!(exit, CheckExit::Exited { code } if code != 0) {
            let (stderr, cut) = text(&self.err, OUTPUT_LIMIT - stdout.len());
            (stderr, cut || self.err_cut)
        } else {
            (String::new(), false)
        };
        CheckResult {
            exit,
            stdout,
            stderr,
            cut: self.out_cut || out_cut || err_cut,
        }
    }
}

fn append(to: &mut Vec<u8>, from: &[u8], limit: usize) -> bool {
    let kept = from.get(..limit.saturating_sub(to.len())).unwrap_or(from);
    to.extend_from_slice(kept);
    kept.len() != from.len()
}

fn text(bytes: &[u8], limit: usize) -> (String, bool) {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    let cut = text.len() > limit;
    text.truncate(text.floor_char_boundary(limit));
    (text, cut)
}

#[cfg(test)]
mod tests {
    use super::super::isolation::Isolation;
    use super::*;

    fn run_ready(ready: Ready, timeout: Duration) -> Result<CheckResult, &'static str> {
        if ready.boxed() {
            run_boxed(
                ready,
                timeout,
                &RunningChecks::default(),
                CheckCaller {
                    seat: "checker".parse().unwrap(),
                    can_read_usage: false,
                },
            )
        } else {
            run_direct(ready, timeout)
        }
    }

    /// What `none` prepares: the command itself, in `dir`.
    fn direct(dir: &std::path::Path, script: &str) -> Ready {
        Ready {
            argv: ["/bin/sh", "-c", script].map(str::to_owned).into(),
            dir: dir.to_owned(),
            grants: Default::default(),
            fds: Vec::new(),
            watch_locks: Vec::new(),
            isolation: Isolation::None,
        }
    }

    fn sandbox(dir: &std::path::Path, script: &str) -> Ready {
        let dir_arg = dir.to_str().unwrap();
        Ready {
            argv: [
                "/usr/bin/bwrap",
                "--die-with-parent",
                "--new-session",
                "--unshare-pid",
                "--ro-bind",
                "/",
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--bind",
                dir_arg,
                dir_arg,
                "--chdir",
                dir_arg,
                "--",
                "/bin/sh",
                "-c",
                script,
            ]
            .map(str::to_owned)
            .into(),
            dir: dir.to_owned(),
            grants: Default::default(),
            fds: Vec::new(),
            watch_locks: Vec::new(),
            isolation: Isolation::Bwrap,
        }
    }

    #[test]
    fn output_is_bounded_across_the_two_pipes_and_success_hides_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = sandbox(
            tmp.path(),
            "head -c 10000 /dev/zero >&2; head -c 10000 /dev/zero; exit 2",
        );
        let got = run_ready(bad, TIMEOUT).unwrap();
        assert_eq!(got.exit, CheckExit::Exited { code: 2 });
        assert_eq!(got.stdout.len(), 10_000);
        assert_eq!(got.stderr.len(), OUTPUT_LIMIT - 10_000);
        assert!(got.cut);
        let ok = sandbox(tmp.path(), "head -c 40000 /dev/zero >&2");
        assert!(run_ready(ok, TIMEOUT).unwrap().quiet());
    }

    #[test]
    fn timeout_kills_the_box_and_its_descendants_even_in_a_new_session() {
        let tmp = tempfile::tempdir().unwrap();
        let command = sandbox(
            tmp.path(),
            "setsid sh -c 'echo ready; sleep 1; touch escaped' & wait",
        );
        let now = Instant::now();
        let got = run_ready(command, Duration::from_millis(300)).unwrap();
        assert_eq!(got.exit, CheckExit::TimedOut);
        assert_eq!(got.stdout, "ready\n");
        assert!(now.elapsed() < Duration::from_secs(1));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!tmp.path().join("escaped").exists());
    }

    #[test]
    fn a_bwrap_setup_error_does_not_expose_its_raw_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let mut command = sandbox(tmp.path(), "true");
        let missing = tmp
            .path()
            .join("private-fixture-login")
            .to_str()
            .unwrap()
            .to_owned();
        command
            .argv
            .splice(1..1, ["--ro-bind".into(), missing.clone(), missing]);
        let got = run_ready(command, TIMEOUT).unwrap();
        assert_eq!(
            got,
            CheckResult::unavailable(
                "bubblewrap failed to set up the check's mounts or namespaces"
            )
        );
    }

    #[test]
    fn an_unboxed_check_runs_in_its_folder_and_reports_its_own_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let got = run_ready(direct(&dir, "pwd; echo detail >&2; exit 3"), TIMEOUT).unwrap();
        assert_eq!(got.exit, CheckExit::Exited { code: 3 });
        assert_eq!(got.stdout, format!("{}\n", dir.display()));
        assert_eq!(got.stderr, "detail\n");
        assert!(run_ready(direct(&dir, "echo detail >&2"), TIMEOUT)
            .unwrap()
            .quiet());
        let killed = run_ready(direct(&dir, "kill -TERM $$"), TIMEOUT).unwrap();
        assert_eq!(
            killed.exit,
            CheckExit::Exited {
                code: 128 + libc::SIGTERM
            }
        );
    }

    #[test]
    fn an_unboxed_timeout_kills_the_checks_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        // The shell has no job control here, so its background child stays in its group.
        let command = direct(tmp.path(), "sleep 100000 & echo $!; wait");
        let got = run_ready(command, Duration::from_secs(2)).unwrap();
        assert_eq!(got.exit, CheckExit::TimedOut);
        let child: u32 = got.stdout.trim().parse().unwrap();
        // Killed with its group, then reaped by whoever adopted it: a zombie until then.
        let end = Instant::now() + TIMEOUT;
        while crate::procid::stat(child).is_some_and(|stat| !stat.zombie) {
            assert!(Instant::now() < end, "{child} outlived the check's group");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
