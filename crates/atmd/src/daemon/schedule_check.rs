//! Runs a scheduled plain command as a direct child of atmd, never as an agent.

use super::Daemon;
use crate::{launcher, seats::SeatStore};
use atm_core::{
    id::SeatName,
    message::{CheckExit, CheckResult},
};
use atm_sandbox::{prepare_check, CheckSpec, PreparedSandbox};
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::{
    fd::{AsRawFd, OwnedFd},
    unix::{fs::DirBuilderExt, process::CommandExt},
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub(super) const MAX_RUNNING: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 16 * 1024;

pub(super) fn run(daemon: &Daemon, seat: &str, command: String) -> CheckResult {
    run_seat(daemon, seat, command).unwrap_or_else(CheckResult::unavailable)
}

fn run_seat(daemon: &Daemon, seat: &str, command: String) -> Result<CheckResult, String> {
    let c = daemon.config();
    let seat: SeatName = seat.parse().map_err(|_| "invalid seat name")?;
    let seats = SeatStore::new(c.paths.clone());
    let (dir, sandbox, known_logins) = {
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
        (dir, cfg.sandbox, known_logins)
    };
    let prepared = prepare_check(&CheckSpec {
        bwrap_program: c.bwrap_exe.clone(),
        host_home: c.host_home.clone(),
        state_root: c.paths.root.clone(),
        seat: seat.clone(),
        dir,
        config: sandbox,
        known_logins,
        command,
    })
    .map_err(|err| {
        eprintln!(
            "atmd: cannot prepare check for {seat}: {err}: {}",
            err.cause()
        );
        err.to_string()
    })?;
    run_box(prepared, TIMEOUT).map_err(|why| why.into())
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

fn known_logins(daemon: &Daemon, seats: &SeatStore) -> Result<Vec<PathBuf>, &'static str> {
    let mut paths: BTreeSet<_> = daemon.logins.known_paths().into_iter().collect();
    for seat in seats
        .list_names()
        .map_err(|_| "cannot list seat login configurations")?
    {
        if let Ok(cfg) = seats.load_config(&seat) {
            paths.extend(cfg.sandbox.logins.into_iter().flatten());
            paths.extend(cfg.sandbox.auth_dir);
        }
    }
    for record in daemon.registry().all().into_iter().flatten() {
        paths.extend(record.grants.active_login);
        paths.extend(record.grants.custom_auth_dir);
        paths.extend(record.grants.hidden_logins);
        paths.extend(record.grants.logins.into_iter().flatten());
        paths.extend(record.sandbox.auth_dir);
        paths.extend(record.sandbox.logins.into_iter().flatten());
    }
    Ok(paths.into_iter().collect())
}

fn run_box(prepared: PreparedSandbox, timeout: Duration) -> Result<CheckResult, &'static str> {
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
    let child = ChildGroup::spawn(&mut command).map_err(|_| "cannot start the check box")?;
    drop((prepared, status_out));
    child
        .capture(OwnedFd::from(status_in), timeout)
        .map_err(|_| "cannot read the check's result")
}

/// Holds the leader until the pipes are drained or until the entire group has been killed. Its
/// PID (and therefore the group's ID) isn't recycled before `wait` reaps it.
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

    fn capture(mut self, status_pipe: OwnedFd, timeout: Duration) -> io::Result<CheckResult> {
        let deadline = Instant::now() + timeout;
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
        let mut pipes = [OwnedFd::from(stdout), OwnedFd::from(stderr), status_pipe]
            .map(|fd| Some(File::from(fd)));
        for pipe in pipes.iter().flatten() {
            make_nonblocking(pipe.as_raw_fd())?;
        }
        let mut output = Captured::default();
        let mut buf = [0; 4096];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Drop kills the group and reaps the leader before another check can take its slot.
                return Ok(output.result(None));
            }
            let mut fds = pipes.each_ref().map(|p| libc::pollfd {
                fd: p.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            });
            let delay = if pipes.iter().all(Option::is_none) {
                if let Some(status) = child.try_wait()? {
                    self.0.take();
                    return Ok(output.result(Some(status)));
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

    fn result(self, status: Option<ExitStatus>) -> CheckResult {
        // Bubblewrap 0.13.1 writes an exit-code record only once the boxed command has run.
        // A setup failure can mention private login mount paths in stderr; never send those errors.
        let block = self
            .status
            .split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok());
        let exit = match status {
            None => CheckExit::TimedOut,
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
    use super::*;

    fn sandbox(dir: &std::path::Path, script: &str) -> PreparedSandbox {
        let dir_arg = dir.to_str().unwrap();
        PreparedSandbox {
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
        }
    }

    #[test]
    fn output_is_bounded_across_the_two_pipes_and_success_hides_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = sandbox(
            tmp.path(),
            "head -c 10000 /dev/zero >&2; head -c 10000 /dev/zero; exit 2",
        );
        let got = run_box(bad, TIMEOUT).unwrap();
        assert_eq!(got.exit, CheckExit::Exited { code: 2 });
        assert_eq!(got.stdout.len(), 10_000);
        assert_eq!(got.stderr.len(), OUTPUT_LIMIT - 10_000);
        assert!(got.cut);
        let ok = sandbox(tmp.path(), "head -c 40000 /dev/zero >&2");
        assert!(run_box(ok, TIMEOUT).unwrap().quiet());
    }

    #[test]
    fn timeout_kills_the_box_and_its_descendants_even_in_a_new_session() {
        let tmp = tempfile::tempdir().unwrap();
        let command = sandbox(
            tmp.path(),
            "setsid sh -c 'echo ready; sleep 1; touch escaped' & wait",
        );
        let now = Instant::now();
        let got = run_box(command, Duration::from_millis(300)).unwrap();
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
        let got = run_box(command, TIMEOUT).unwrap();
        assert_eq!(
            got,
            CheckResult::unavailable(
                "bubblewrap failed to set up the check's mounts or namespaces"
            )
        );
    }
}
