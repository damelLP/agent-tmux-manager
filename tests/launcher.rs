//! The launcher, run as `atmd` will run it: a spec on stdin, one report line on stdout.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use atm_core::procid::ProcId;
use atmd::launcher::{Report, Spec};
use atmd::procid::{stat, Held, ProcIdExt};

const FAKE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-harness");

/// One launcher run. Whatever it left running is killed on drop.
struct Run {
    tmp: tempfile::TempDir,
    spec: Spec,
    report: Report,
    /// Pid and exit code of the program the test ran, which is not the launcher that stays.
    ran: (u32, Option<i32>),
    /// The reading end of the pipe the report came through.
    report_pipe: ChildStdout,
}

fn launch(env: &[(&str, &str)], edit: impl FnOnce(&mut Spec)) -> Run {
    launch_holding(env, &[], edit)
}

/// `launch`, with `held` (and the spec's `fds`) open in the launcher as a careless caller of `atmd` would leave them.
fn launch_holding(env: &[(&str, &str)], held: &[RawFd], edit: impl FnOnce(&mut Spec)) -> Run {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir(root.join("work")).unwrap();
    let mut spec = Spec {
        dir: root.join("work"),
        argv: vec![FAKE.to_string()],
        atm_core_home: None,
        input: root.join("in"),
        output: root.join("out"),
        grace_ms: 300,
        replacement: None,
        fds: Vec::new(),
    };
    edit(&mut spec);
    let json = serde_json::to_string(&spec).unwrap();
    let inherited = held.iter().chain(&spec.fds).copied().collect();
    let (report, ran, report_pipe) = run_launcher(&json, &root.join("log"), env, inherited);
    Run {
        tmp,
        spec,
        report,
        ran,
        report_pipe,
    }
}

/// Runs the launcher with `spec` on its stdin and reads its one line of report.
fn run_launcher(
    spec: &str,
    log: &Path,
    env: &[(&str, &str)],
    inherited: Vec<RawFd>,
) -> (Report, (u32, Option<i32>), ChildStdout) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_atm-launcher"));
    command
        .env("FAKE_LOG", log)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    atmd::launcher::inherit(&mut command, inherited);
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(spec.as_bytes())
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let ran = (child.id(), child.wait().unwrap().code());
    let report = serde_json::from_str(&line).unwrap_or_else(|err| panic!("report {line:?}: {err}"));
    (report, ran, stdout.into_inner())
}

impl Run {
    fn log(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap().join("log")
    }

    /// The launcher and the agent of a run that started.
    fn started(&self) -> (ProcId, ProcId) {
        match &self.report {
            Report::Started { launcher, agent } => (*launcher, *agent),
            Report::Failed { error } => panic!("launch failed: {error}"),
        }
    }

    /// The value of the first `<key>: <value>` line the fake harness logs, once it is there.
    fn logged(&self, key: &str) -> String {
        let mut found = None;
        until(&format!("'{key}:' in the log"), 2, || {
            let log = fs::read_to_string(self.log()).unwrap_or_default();
            found = log
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{key}: ")).map(str::to_string));
            found.is_some()
        });
        found.unwrap()
    }

    /// Waits for the end of the report pipe, which comes when no process holds its writing end any more. The
    /// launcher closes its own copy just after it writes the report. False when the pipe is still held after a
    /// wait that only a leak can outlast.
    fn report_pipe_closed(&self) -> bool {
        let mut end = libc::pollfd {
            fd: self.report_pipe.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: one pollfd, which lives past the call.
        unsafe { libc::poll(&mut end, 1, 30_000) == 1 && end.revents & libc::POLLHUP != 0 }
    }

    /// Waits until the agent reads its input. Its start-up is then over, and with it the descriptors the fake
    /// harness opens and moves while it writes its log.
    fn agent_reading(&self) {
        self.send("reading\n");
        until("the agent to echo a line", 2, || {
            self.output_has("reading\n")
        });
    }

    fn output_has(&self, text: &str) -> bool {
        fs::read_to_string(&self.spec.output)
            .unwrap_or_default()
            .contains(text)
    }

    fn send(&self, line: &str) {
        let mut pipe = fs::OpenOptions::new()
            .write(true)
            .open(&self.spec.input)
            .unwrap();
        pipe.write_all(line.as_bytes()).unwrap();
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        for pid in marked(&self.log()) {
            // Held first, checked second: the process signalled is one this run started.
            if let Ok(Some(held)) = Held::open_pid(pid) {
                if marked(&self.log()).contains(&pid) {
                    let _ = held.signal(libc::SIGKILL);
                }
            }
        }
    }
}

/// Every process started under this run: they all inherit its own `FAKE_LOG` path.
fn marked(log: &Path) -> Vec<u32> {
    let needle = format!("FAKE_LOG={}\0", log.display());
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let environ = fs::read(entry.path().join("environ")).unwrap_or_default();
        if String::from_utf8_lossy(&environ).contains(&needle) && ProcId::of(pid).is_some() {
            found.push(pid);
        }
    }
    found
}

/// What each open descriptor of a process points at.
fn fds(pid: u32) -> Vec<(u32, PathBuf)> {
    let entries = fs::read_dir(format!("/proc/{pid}/fd")).unwrap().flatten();
    entries
        .map(|entry| {
            (
                entry.file_name().to_str().unwrap().parse().unwrap(),
                fs::read_link(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn gone(id: ProcId) -> bool {
    ProcId::of(id.pid) != Some(id)
}

fn signal(id: ProcId, signal: i32) {
    Held::open(id)
        .unwrap()
        .expect("still running")
        .signal(signal)
        .unwrap();
}

#[test]
fn reports_and_detaches() {
    let run = launch(&[], |_| {});
    let (launcher, agent) = run.started();
    assert_eq!(run.ran.1, Some(0));
    assert_ne!(run.ran.0, launcher.pid);
    assert_eq!(ProcId::of(launcher.pid), Some(launcher));
    assert_eq!(ProcId::of(agent.pid), Some(agent));
    let found = stat(launcher.pid).unwrap();
    assert_eq!(found.sid, launcher.pid);
    assert_ne!(found.ppid, std::process::id());
    assert_eq!(stat(agent.pid).unwrap().ppid, launcher.pid);
    assert_eq!(run.logged("cwd"), run.spec.dir.display().to_string());
    assert_eq!(run.logged("pid"), agent.pid.to_string());
}

#[test]
fn only_the_launcher_and_agent_hold_the_agents_files() {
    let run = launch(&[], |_| {});
    let (launcher, agent) = run.started();
    // Whoever ran the launcher reads the report to its end: neither process may still hold that pipe.
    assert!(
        run.report_pipe_closed(),
        "some process still holds the report pipe"
    );
    run.agent_reading();
    let (input, output) = (&run.spec.input, &run.spec.output);
    let at = |fds: &[(u32, PathBuf)], fd: u32| {
        fds.iter().find(|(n, _)| *n == fd).map(|(_, to)| to.clone())
    };

    let of_launcher = fds(launcher.pid);
    assert_eq!(at(&of_launcher, 0), Some(PathBuf::from("/dev/null")));
    assert_eq!(at(&of_launcher, 1).as_ref(), Some(output));
    assert_eq!(at(&of_launcher, 2).as_ref(), Some(output));
    assert!(
        of_launcher.iter().any(|(_, to)| to == input),
        "the launcher keeps the pipe open"
    );

    let of_agent = fds(agent.pid);
    assert_eq!(at(&of_agent, 0).as_ref(), Some(input));
    assert_eq!(at(&of_agent, 1).as_ref(), Some(output));
    assert_eq!(at(&of_agent, 2).as_ref(), Some(output));

    assert_eq!(
        fs::metadata(output).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(input).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn only_the_handed_descriptors_reach_the_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let stray = fs::File::create(tmp.path().join("stray")).unwrap();
    let handed = fs::File::create(tmp.path().join("handed")).unwrap();
    let run = launch_holding(&[], &[stray.as_raw_fd()], |spec| {
        spec.fds = vec![handed.as_raw_fd()]
    });
    let (_, agent) = run.started();
    run.agent_reading();

    let held: Vec<PathBuf> = fds(agent.pid).into_iter().map(|(_, to)| to).collect();
    let canonical = |name: &str| tmp.path().join(name).canonicalize().unwrap();
    assert!(held.contains(&canonical("handed")), "{held:?}");
    assert!(!held.contains(&canonical("stray")), "{held:?}");
}

#[test]
fn input_pipe_stays_open() {
    let run = launch(&[], |_| {});
    let (_, agent) = run.started();
    run.send("a\n");
    run.send("b\n");
    until("both lines in the output", 2, || run.output_has("a\nb\n"));
    assert!(!gone(agent));
}

#[test]
fn agent_exit_ends_launcher() {
    let run = launch(&[], |_| {});
    let (launcher, agent) = run.started();
    run.send("exit\n");
    until("the launcher to end", 2, || gone(launcher));
    assert!(gone(agent));
}

#[test]
fn term_ends_everything() {
    // A grace far longer than the wait below: the agent must end because it was told to, not swept.
    let run = launch(&[], |spec| spec.grace_ms = 30_000);
    let (launcher, agent) = run.started();
    run.logged("pid");
    signal(launcher, libc::SIGTERM);
    until("launcher and agent to end", 2, || {
        gone(launcher) && gone(agent)
    });
}

#[test]
fn term_ignored_is_killed_after_grace() {
    // The child is logged after the trap is set, so waiting for it means SIGTERM is already ignored.
    let run = launch(
        &[("FAKE_IGNORE_TERM", "1"), ("FAKE_CHILD", "plain")],
        |_| {},
    );
    let (launcher, agent) = run.started();
    run.logged("child");
    let sent = Instant::now();
    signal(launcher, libc::SIGTERM);
    until("launcher and agent to end", 3, || {
        gone(launcher) && gone(agent)
    });
    assert!(
        sent.elapsed() >= Duration::from_millis(run.spec.grace_ms),
        "the agent got no grace"
    );
}

#[test]
fn sweep_kills_a_grandchild_that_called_setsid() {
    let run = launch(&[("FAKE_CHILD", "setsid")], |_| {});
    let (launcher, _) = run.started();
    let pid: u32 = run.logged("child").parse().unwrap();
    until("the grandchild's own session", 2, || {
        stat(pid).is_some_and(|found| found.sid == pid)
    });
    let child = ProcId::of(pid).unwrap();
    signal(launcher, libc::SIGTERM);
    until("the grandchild and the launcher to end", 2, || {
        gone(child) && gone(launcher)
    });
}

#[test]
fn spawn_failure_is_reported() {
    let run = launch(&[], |spec| spec.argv = vec!["/no/such/bin".to_string()]);
    match &run.report {
        Report::Failed { error } => assert!(error.contains("/no/such/bin"), "{error}"),
        Report::Started { .. } => panic!("started /no/such/bin"),
    }
    until("no launcher to remain", 2, || marked(&run.log()).is_empty());
}

#[test]
fn agent_dies_with_a_killed_launcher() {
    let run = launch(&[], |_| {});
    let (launcher, agent) = run.started();
    signal(launcher, libc::SIGKILL);
    until("the agent to end", 2, || gone(agent));
}

#[test]
fn bad_spec_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let no_argv = format!(
        r#"{{"dir":"/","argv":[],"input":"{0}/in","output":"{0}/out","grace_ms":300}}"#,
        tmp.path().display()
    );
    for spec in ["{", no_argv.as_str()] {
        let (report, ran, _) = run_launcher(spec, &tmp.path().join("log"), &[], Vec::new());
        match report {
            Report::Failed { error } => assert!(error.starts_with("bad spec"), "{error}"),
            Report::Started { .. } => panic!("started from {spec}"),
        }
        assert_eq!(ran.1, Some(2));
    }
    assert!(!tmp.path().join("in").exists() && !tmp.path().join("out").exists());
}
