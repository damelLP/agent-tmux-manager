//! The launcher, run as `atmd` will run it: a spec on stdin, one report line on stdout.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use atm_core::paths::Paths;
use atm_core::procid::ProcId;
use atm_sandbox::{HarnessKind, SandboxConfig, SandboxSpec, SeatMounts};
use atmd::launcher::{LockKillReport, LockWatchMarker, LockWatchMarkers, Report, Spec, WatchLock};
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
        watch_locks: Vec::new(),
        bwrap_mount_sync: false,
        lock_kill_report: None,
        lock_watch_markers: None,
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

struct RealBoxHost {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    atm: PathBuf,
    work: PathBuf,
}

impl RealBoxHost {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let state = root.join("state");
        let work = home.join("work");
        let atm = root.join("bin/atm");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(state.join("run")).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(atm.parent().unwrap()).unwrap();
        fs::write(&atm, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _tmp: tmp,
            home,
            state,
            atm,
            work,
        }
    }

    fn sandbox_spec(
        &self,
        harness: HarnessKind,
        script: &str,
        config: SandboxConfig,
        seat: Option<SeatMounts>,
    ) -> SandboxSpec {
        SandboxSpec {
            bwrap_program: "/usr/bin/bwrap".into(),
            host_home: self.home.clone(),
            paths: Paths::at(&self.state),
            state_run: self.state.join("run"),
            scratch_dir: self.state.join("agents/a/scratch"),
            image_inbox: None,
            atm_bin: self.atm.clone(),
            harness,
            harness_bin: "/usr/bin/sh".into(),
            dir: self.work.clone(),
            wrapper: Vec::new(),
            harness_argv: vec!["/usr/bin/sh".into(), "-c".into(), script.into()],
            manage: false,
            config,
            known_logins: Vec::new(),
            login_masks: Vec::new(),
            agent: None,
            seat,
        }
    }
}

/// Ensures a launched real-bwrap test process is always cleaned up even if an assertion panics.
struct Guarded(Option<Held>);

impl Guarded {
    fn hold(id: ProcId) -> Self {
        Self(Held::open(id).unwrap())
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        if let Some(held) = &self.0 {
            let _ = held.signal(libc::SIGCONT);
            let _ = held.signal(libc::SIGKILL);
        }
    }
}

fn make_fifo(path: &Path) {
    let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path.
    assert_eq!(
        unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn launch_real_box(
    host: &RealBoxHost,
    prepared: atm_sandbox::PreparedSandbox,
    grace_ms: u64,
) -> (Spec, Report, ChildStdout) {
    let run_dir = host.state.join("agents/a");
    fs::create_dir_all(&run_dir).unwrap();
    let fds: Vec<i32> = prepared.fds.iter().map(AsRawFd::as_raw_fd).collect();
    let spec = Spec {
        dir: prepared.dir,
        argv: prepared.argv,
        atm_core_home: None,
        input: run_dir.join("in"),
        output: run_dir.join("out"),
        grace_ms,
        replacement: None,
        fds: fds.clone(),
        watch_locks: prepared.watch_locks,
        bwrap_mount_sync: true,
        lock_kill_report: Some(run_dir.join("lock-kill.json")),
        lock_watch_markers: Some(LockWatchMarkers {
            running: run_dir.join("lock-watch.running"),
            killed: run_dir.join("lock-watch.killed"),
        }),
    };
    let json = serde_json::to_string(&spec).unwrap();
    let (report, ran, report_pipe) = run_launcher(&json, &run_dir.join("log"), &[], fds);
    drop(prepared.fds);
    assert_eq!(ran.1, Some(0));
    (spec, report, report_pipe)
}

fn atomic_replace(target: &Path, body: &str) {
    let tmp = target.with_file_name(format!(
        ".{}.replace.tmp",
        target.file_name().unwrap().to_str().unwrap()
    ));
    fs::write(&tmp, body).unwrap();
    fs::rename(&tmp, target).unwrap();
}

/// Real `bwrap` + real `atm-launcher`: unrelated sibling renames and boxed `EBUSY` rename/rm
/// attempts keep the box alive, while a host atomic rename over a locked login file (or moving an
/// intermediate parent folder of a nested lock) immediately `SIGKILL`s the box with no grace delay.
#[test]
fn real_bwrap_kills_box_immediately_when_host_renames_locked_login_file() {
    #[derive(Clone, Copy)]
    enum Case {
        ClaudeSettings,
        ClaudeNestedHookParent,
        PiRelocatedSeatMcp,
        FreehandConfig,
        AgySeatConfigMasked,
        AgySeatConfigOverlay,
    }

    for case in [
        Case::ClaudeSettings,
        Case::ClaudeNestedHookParent,
        Case::PiRelocatedSeatMcp,
        Case::FreehandConfig,
        Case::AgySeatConfigMasked,
        Case::AgySeatConfigOverlay,
    ] {
        let host = RealBoxHost::new();
        let ready_fifo = host.work.join("ready.fifo");
        make_fifo(&ready_fifo);
        // Open O_RDWR in parent so writes inside the box never block waiting for a reader.
        let ready_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ready_fifo)
            .unwrap();
        let mut ready = BufReader::new(ready_file);

        struct Scenario {
            _keep: Option<tempfile::TempDir>,
            harness: HarnessKind,
            config: SandboxConfig,
            seat: Option<SeatMounts>,
            boxed_locked: PathBuf,
            host_sibling: PathBuf,
            trigger_detach: Box<dyn FnOnce()>,
        }
        let scenario = match case {
            Case::ClaudeSettings => {
                let claude = host.home.join(".claude");
                fs::write(claude.join("settings.json"), r#"{"v":1}"#).unwrap();
                fs::write(claude.join(".credentials.json"), "tok1").unwrap();
                let target = claude.join("settings.json");
                Scenario {
                    _keep: None,
                    harness: HarnessKind::Claude,
                    config: SandboxConfig::default(),
                    seat: None,
                    boxed_locked: target.clone(),
                    host_sibling: claude.join(".credentials.json"),
                    trigger_detach: Box::new(move || atomic_replace(&target, r#"{"v":2}"#)),
                }
            }
            Case::ClaudeNestedHookParent => {
                let claude = host.home.join(".claude");
                fs::create_dir_all(claude.join("bin")).unwrap();
                fs::write(claude.join("bin/guard"), "#!/bin/sh\n").unwrap();
                fs::write(
                    claude.join("settings.json"),
                    r#"{"statusLine":{"command":"$CLAUDE_CONFIG_DIR/bin/guard"}}"#,
                )
                .unwrap();
                let bin_dir = claude.join("bin");
                Scenario {
                    _keep: None,
                    harness: HarnessKind::Claude,
                    config: SandboxConfig::default(),
                    seat: None,
                    boxed_locked: bin_dir.join("guard"),
                    host_sibling: claude.join(".credentials.json"),
                    trigger_detach: Box::new(move || {
                        fs::rename(&bin_dir, bin_dir.with_file_name("bin.old")).unwrap();
                        fs::create_dir(&bin_dir).unwrap();
                    }),
                }
            }
            Case::PiRelocatedSeatMcp => {
                // Custom login roots cannot sit under /tmp, even inside a fake home.
                let accounts = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
                let pi_auth = fs::canonicalize(accounts.path()).unwrap().join("pi-b");
                fs::create_dir_all(pi_auth.join("agent")).unwrap();
                let runtime = host.state.join("agents/a/seat-runtime");
                fs::create_dir_all(&runtime).unwrap();
                let seat_mcp = runtime.join("mcp.json");
                fs::write(&seat_mcp, r#"{"mcpServers":{"seat":{"command":"true"}}}"#).unwrap();
                let host_mcp = pi_auth.join("agent/mcp.json");
                Scenario {
                    _keep: Some(accounts),
                    harness: HarnessKind::Pi,
                    config: SandboxConfig {
                        auth_dir: Some(pi_auth.clone()),
                        ..Default::default()
                    },
                    seat: Some(SeatMounts {
                        mask_harness_personal: true,
                        overlays: vec![(seat_mcp, host.home.join(".pi/agent/mcp.json"))],
                        ..Default::default()
                    }),
                    boxed_locked: host.home.join(".pi/agent/mcp.json"),
                    host_sibling: pi_auth.join("agent/auth.json"),
                    trigger_detach: Box::new(move || {
                        atomic_replace(&host_mcp, r#"{"mcpServers":{}}"#);
                    }),
                }
            }
            Case::FreehandConfig => {
                let fh = host.home.join(".freehand");
                fs::create_dir_all(&fh).unwrap();
                fs::write(fh.join("config.json"), r#"{"v":1}"#).unwrap();
                fs::write(fh.join("auth.json"), "tok1").unwrap();
                let target = fh.join("config.json");
                Scenario {
                    _keep: None,
                    harness: HarnessKind::Freehand,
                    config: SandboxConfig::default(),
                    seat: None,
                    boxed_locked: target.clone(),
                    host_sibling: fh.join("auth.json"),
                    trigger_detach: Box::new(move || atomic_replace(&target, r#"{"v":2}"#)),
                }
            }
            Case::AgySeatConfigMasked | Case::AgySeatConfigOverlay => {
                let agy_cli = host.home.join(".gemini/antigravity-cli");
                let agy_cfg = host.home.join(".gemini/config");
                fs::create_dir_all(&agy_cli).unwrap();
                fs::create_dir_all(&agy_cfg).unwrap();
                let target = agy_cfg.join("mcp_config.json");
                fs::write(&target, r#"{"mcpServers":{"owner":{"command":"false"}}}"#).unwrap();
                fs::write(agy_cfg.join("config.json"), r#"{"v":1}"#).unwrap();
                let overlays = if matches!(case, Case::AgySeatConfigOverlay) {
                    let runtime = host.state.join("agents/a/seat-runtime");
                    fs::create_dir_all(&runtime).unwrap();
                    let seat_mcp = runtime.join("mcp_config.json");
                    fs::write(&seat_mcp, r#"{"mcpServers":{"seat":{"command":"true"}}}"#).unwrap();
                    vec![(seat_mcp, target.clone())]
                } else {
                    Vec::new()
                };
                Scenario {
                    _keep: None,
                    harness: HarnessKind::Agy,
                    config: SandboxConfig::default(),
                    seat: Some(SeatMounts {
                        mask_harness_personal: true,
                        overlays,
                        ..Default::default()
                    }),
                    boxed_locked: target.clone(),
                    host_sibling: agy_cfg.join("config.json"),
                    trigger_detach: Box::new(move || {
                        atomic_replace(&target, r#"{"mcpServers":{"new":{"command":"false"}}}"#);
                    }),
                }
            }
        };
        let Scenario {
            _keep,
            harness,
            config,
            seat,
            boxed_locked,
            host_sibling,
            trigger_detach,
        } = scenario;

        // Ignore SIGTERM so only an immediate SIGKILL (not a 30s graceful shutdown) can stop us fast.
        let script = format!(
            r#"trap '' TERM
fds="$(ls /proc/self/fd | tr '\n' ' ')"
printf 'READY %s\n' "$fds" > '{ready}'
while IFS= read -r cmd; do
  case "$cmd" in
    ping) printf 'PONG\n' > '{ready}' ;;
    try_ebusy)
      tmp="$(dirname '{locked}')/.box-try.tmp"
      printf 'x' > "$tmp"
      if mv "$tmp" '{locked}' 2>/dev/null; then printf 'BAD_MV\n' > '{ready}'; exit 20; fi
      rm -f "$tmp"
      if rm '{locked}' 2>/dev/null; then printf 'BAD_RM\n' > '{ready}'; exit 21; fi
      printf 'EBUSY_OK\n' > '{ready}'
      ;;
  esac
done
"#,
            ready = ready_fifo.display(),
            locked = boxed_locked.display(),
        );
        let prepared =
            atm_sandbox::prepare(&host.sandbox_spec(harness, &script, config, seat)).unwrap();
        let (spec, report, _report_pipe) = launch_real_box(&host, prepared, 30_000);
        let (launcher, agent) = match report {
            Report::Started { launcher, agent } => (launcher, agent),
            Report::Failed { error } => panic!("launch failed: {error}"),
        };
        let guard_launcher = Guarded::hold(launcher);
        let guard_agent = Guarded::hold(agent);

        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        assert!(
            line.starts_with("READY "),
            "unexpected startup line: {line:?}"
        );
        // Only stdin/stdout/stderr plus `ls`'s directory fd (3) may be open inside the box.
        let open_fds: Vec<&str> = line
            .trim()
            .strip_prefix("READY ")
            .unwrap()
            .split_whitespace()
            .collect();
        assert_eq!(open_fds, ["0", "1", "2", "3"], "leaked fds: {open_fds:?}");

        let send_cmd = |cmd: &str| {
            let mut pipe = fs::OpenOptions::new()
                .write(true)
                .open(&spec.input)
                .unwrap();
            writeln!(pipe, "{cmd}").unwrap();
        };

        // 1. Unrelated sibling atomic rename on the host must keep the box alive.
        atomic_replace(&host_sibling, "tok2");
        send_cmd("ping");
        line.clear();
        ready.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "PONG");

        // While running, both pre-created lock-watch markers exist for this launcher.
        let markers = spec.lock_watch_markers.as_ref().unwrap();
        for marker_path in [&markers.running, &markers.killed] {
            let marker: LockWatchMarker =
                serde_json::from_slice(&fs::read(marker_path).unwrap()).unwrap();
            assert_eq!(marker.launcher, launcher);
        }

        // 2. Failed EBUSY rename/unlink by the boxed process itself must not kill the box.
        send_cmd("try_ebusy");
        line.clear();
        ready.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "EBUSY_OK");

        // 3. Host rename over the locked file (or moving its parent) kills the box immediately.
        let started_kill = Instant::now();
        trigger_detach();
        assert!(
            guard_launcher
                .0
                .as_ref()
                .unwrap()
                .exited(Duration::from_secs(10))
                .unwrap(),
            "launcher did not exit promptly on lock detach"
        );
        assert!(
            !markers.running.exists(),
            "running marker must be unlinked on lock detach"
        );
        let killed_marker: LockWatchMarker =
            serde_json::from_slice(&fs::read(&markers.killed).unwrap()).unwrap();
        assert_eq!(
            killed_marker.launcher, launcher,
            "killed marker must remain with this launcher id on lock detach"
        );
        assert!(
            guard_agent
                .0
                .as_ref()
                .unwrap()
                .exited(Duration::from_secs(10))
                .unwrap(),
            "boxed agent did not die promptly on lock detach"
        );
        assert!(
            started_kill.elapsed() < Duration::from_secs(10),
            "kill waited for grace period instead of immediate SIGKILL"
        );
        let report_path = spec.lock_kill_report.as_ref().unwrap();
        let kill_report: LockKillReport =
            serde_json::from_slice(&fs::read(report_path).unwrap()).unwrap();
        assert_eq!(kill_report.launcher, launcher);
        assert!(
            kill_report.path.is_some(),
            "expected replaced path in lock kill report: {kill_report:?}"
        );
    }
}

/// Replacing a locked login file between `atm_sandbox::prepare` and `bwrap` completing mounts
/// causes `atm-launcher` to kill `bwrap` while paused on `--block-fd` and return `Report::Failed`
/// before the boxed command ever executes.
#[test]
fn real_bwrap_refuses_start_when_lock_replaced_before_mounts_finish() {
    let host = RealBoxHost::new();
    let claude = host.home.join(".claude");
    let settings = claude.join("settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();
    let marker = host.work.join("boxed-ran");

    let script = format!("echo ran > '{}'\n", marker.display());
    let prepared = atm_sandbox::prepare(&host.sandbox_spec(
        HarnessKind::Claude,
        &script,
        SandboxConfig::default(),
        None,
    ))
    .unwrap();

    // Host replaces settings.json after prepare() recorded its (dev, ino), before launcher arms.
    atomic_replace(&settings, r#"{"v":2}"#);

    let (spec, report, _pipe) = launch_real_box(&host, prepared, 30_000);
    match report {
        Report::Failed { error } => {
            assert!(
                error.contains("detached") && error.contains("settings.json"),
                "unexpected failure: {error}"
            );
        }
        Report::Started { launcher, .. } => {
            let _g = Guarded::hold(launcher);
            panic!("launcher started a box whose lock was replaced before mounts finished");
        }
    }
    let markers = spec.lock_watch_markers.as_ref().unwrap();
    assert!(
        !markers.running.exists() && !markers.killed.exists(),
        "failed start must clean up both pre-created lock-watch markers"
    );
    assert!(
        !marker.exists(),
        "boxed command must never execute when post-mount verification fails"
    );
}

/// Opens a pidfd for `id` and confirms `ProcId::of(id.pid) == Some(id)` so polling it cannot
/// accidentally watch a reused pid.
fn open_verified_pidfd(id: ProcId) -> OwnedFd {
    // SAFETY: `pidfd_open` takes two integer arguments.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, id.pid as libc::pid_t, 0u32) };
    assert!(
        raw >= 0,
        "pidfd_open({}) failed: {}",
        id.pid,
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw` is a fresh fd returned by `pidfd_open`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    assert_eq!(
        ProcId::of(id.pid),
        Some(id),
        "launcher pid {} changed identity",
        id.pid
    );
    fd
}

/// Waits with `poll(2)` on both the box's ready FIFO and the launcher's pidfd so an unexpected
/// launcher kill fails immediately instead of hanging on the O_RDWR FIFO.
fn read_line_or_launcher_exit(
    ready: &mut BufReader<File>,
    launcher_pidfd: &OwnedFd,
    report_path: &Path,
    what: &str,
) -> String {
    if ready.buffer().contains(&b'\n') {
        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        return line;
    }
    let mut pfds = [
        libc::pollfd {
            fd: ready.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: launcher_pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `pfds` holds two valid `pollfd` entries for the duration of the call.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 60_000) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll waiting for {what}: {err}");
        }
        assert!(rc > 0, "timed out waiting for {what}");
        if pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            let report = fs::read_to_string(report_path).unwrap_or_else(|_| "<none>".into());
            panic!(
                "launcher exited or pidfd errored ({:#x}) while waiting for {what} (report: {report})",
                pfds[1].revents
            );
        }
        if pfds[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            panic!(
                "FIFO poll error ({:#x}) while waiting for {what}",
                pfds[0].revents
            );
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            let mut line = String::new();
            let n = ready.read_line(&mut line).unwrap();
            assert!(n > 0, "FIFO reached EOF while waiting for {what}");
            return line;
        }
        if pfds[0].revents & libc::POLLHUP != 0 {
            panic!("FIFO hung up while waiting for {what}");
        }
    }
}

/// Stops `launcher` with `SIGSTOP`, waits for state `T` (Linux has no `waitid(WSTOPPED)` event
/// for a detached non-child, so yield while checking `/proc/<pid>/stat` and launcher liveness),
/// runs `while_stopped`, and resumes it with `SIGCONT`.
fn while_launcher_stopped(held_launcher: &Held, pid: u32, while_stopped: impl FnOnce()) {
    held_launcher.signal(libc::SIGSTOP).unwrap();
    let stat_path = format!("/proc/{pid}/stat");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut stopped = false;
    while Instant::now() < deadline {
        assert!(
            !held_launcher.exited(Duration::ZERO).unwrap(),
            "launcher pid {pid} exited before entering stopped (T) state"
        );
        if let Ok(content) = fs::read_to_string(&stat_path) {
            if content
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('T'))
            {
                stopped = true;
                break;
            }
        }
        std::thread::yield_now();
    }
    assert!(
        stopped,
        "launcher pid {pid} did not enter stopped (T) state"
    );
    while_stopped();
    held_launcher.signal(libc::SIGCONT).unwrap();
}

fn is_poll_syscall(nr: i64) -> bool {
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    if nr == libc::SYS_poll {
        return true;
    }
    nr == libc::SYS_ppoll
}

/// Waits until `launcher` has drained its queued `inotify` events, verified `mountinfo`, and
/// returned to sleeping (`S`) in `poll(2)` / `ppoll(2)`, failing immediately if it exited instead.
/// Prefers `/proc/<pid>/syscall` when readable (e.g. root or `ptrace_scope=0`) and falls back to
/// `/proc/<pid>/wchan` containing `"poll"` (never accepting `"0"`) when Yama `ptrace_scope=1`
/// denies `/proc/<pid>/syscall` on a detached non-child.
fn wait_launcher_back_in_poll(held_launcher: &Held, pid: u32, report_path: &Path) {
    let stat_path = format!("/proc/{pid}/stat");
    let syscall_path = format!("/proc/{pid}/syscall");
    let wchan_path = format!("/proc/{pid}/wchan");
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if held_launcher.exited(Duration::ZERO).unwrap() {
            let report = fs::read_to_string(report_path).unwrap_or_else(|_| "<none>".into());
            panic!("launcher exited while draining overflow (report: {report})");
        }
        let sleeping = fs::read_to_string(&stat_path)
            .ok()
            .and_then(|c| c.rsplit_once(") ").map(|(_, rest)| rest.starts_with('S')))
            .unwrap_or(false);
        if sleeping {
            let in_poll = match fs::read_to_string(&syscall_path) {
                Ok(s) => s
                    .split_whitespace()
                    .next()
                    .and_then(|nr| nr.parse::<i64>().ok())
                    .is_some_and(is_poll_syscall),
                Err(_) => fs::read_to_string(&wchan_path)
                    .ok()
                    .is_some_and(|w| w.trim().contains("poll")),
            };
            if in_poll {
                return;
            }
        }
        std::thread::yield_now();
    }
    panic!("launcher pid {pid} did not return to poll() after overflow");
}

fn flood_sibling_renames(dir: &Path) {
    let max_events: usize = fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let a = dir.join(".overflow-a");
    let b = dir.join(".overflow-b");
    fs::write(&a, "x").unwrap();
    // Each rename emits IN_MOVED_FROM + IN_MOVED_TO (2 events); exceed max_queued_events cleanly.
    let pairs = max_events / 2 + 512;
    for _ in 0..pairs {
        fs::rename(&a, &b).unwrap();
        fs::rename(&b, &a).unwrap();
    }
}

/// Real kernel `IN_Q_OVERFLOW` from sibling temp-file renames checks `/proc/<child_pid>/mountinfo`:
/// - When every real protected lock mount (`box_path: Some(_)`) is still intact — including boxes
///   with watched non-mount intermediate directories such as `<repo>/.git`, `~/.claude/bin`, and
///   relocated Pi `agent/` — the box stays alive (preventing cross-seat overflow DoS), and a
///   subsequent real detach still kills it.
/// - When a real detach (either replacing a leaf lock or moving a watched intermediate directory
///   like `<repo>/.git` or `~/.claude/bin`) was hidden inside the overflow flood, `mountinfo`
///   catches the missing leaf mount and immediately `SIGKILL`s the box.
#[test]
fn real_bwrap_overflow_verifies_mountinfo_to_survive_sibling_flood_and_catch_real_detach() {
    #[derive(Clone, Copy)]
    enum OverflowCase {
        ClaudeSibling,
        ClaudeDetach,
        ClaudeGitAndNestedHookSibling,
        ClaudeGitDirMoveDuringOverflow,
        ClaudeNestedHookDirMoveDuringOverflow,
        PiRelocatedSibling,
    }
    for case in [
        OverflowCase::ClaudeSibling,
        OverflowCase::ClaudeDetach,
        OverflowCase::ClaudeGitAndNestedHookSibling,
        OverflowCase::ClaudeGitDirMoveDuringOverflow,
        OverflowCase::ClaudeNestedHookDirMoveDuringOverflow,
        OverflowCase::PiRelocatedSibling,
    ] {
        let host = RealBoxHost::new();

        struct OverflowSetup {
            _keep: Option<tempfile::TempDir>,
            harness: HarnessKind,
            config: SandboxConfig,
            seat: Option<SeatMounts>,
            work_dir: PathBuf,
            flood_dir: PathBuf,
            /// Paths that must appear in `watch_locks` with `box_path: None`.
            expected_intermediates: Vec<PathBuf>,
            /// Action run inside the overflow flood (after filling the queue) when testing a hidden detach.
            hidden_detach: Option<Box<dyn FnOnce()>>,
            /// Expected prefix/exact path named in `LockKillReport.path` on a hidden detach.
            expected_detach_prefix: Option<PathBuf>,
            /// Action run after proving the box survived an intact overflow flood.
            post_survive_detach: Option<Box<dyn FnOnce()>>,
        }

        let setup = match case {
            OverflowCase::ClaudeSibling | OverflowCase::ClaudeDetach => {
                let claude = host.home.join(".claude");
                let settings = claude.join("settings.json");
                fs::write(&settings, r#"{"v":1}"#).unwrap();
                let is_detach = matches!(case, OverflowCase::ClaudeDetach);
                let target_a = settings.clone();
                let target_b = settings.clone();
                OverflowSetup {
                    _keep: None,
                    harness: HarnessKind::Claude,
                    config: SandboxConfig::default(),
                    seat: None,
                    work_dir: host.work.clone(),
                    flood_dir: claude,
                    expected_intermediates: Vec::new(),
                    hidden_detach: is_detach.then(|| {
                        Box::new(move || atomic_replace(&target_a, r#"{"v":2}"#))
                            as Box<dyn FnOnce()>
                    }),
                    expected_detach_prefix: is_detach.then_some(settings),
                    post_survive_detach: (!is_detach).then(|| {
                        Box::new(move || atomic_replace(&target_b, r#"{"v":2}"#))
                            as Box<dyn FnOnce()>
                    }),
                }
            }
            OverflowCase::ClaudeGitAndNestedHookSibling
            | OverflowCase::ClaudeGitDirMoveDuringOverflow => {
                let repo = host.home.join("repo");
                fs::create_dir_all(&repo).unwrap();
                run_git(&repo, &["init", "-b", "main"]);
                let claude = host.home.join(".claude");
                let bin_dir = claude.join("bin");
                fs::create_dir_all(&bin_dir).unwrap();
                fs::write(bin_dir.join("guard"), "#!/bin/sh\n").unwrap();
                fs::write(
                    claude.join("settings.json"),
                    r#"{"statusLine":{"command":"$CLAUDE_CONFIG_DIR/bin/guard"}}"#,
                )
                .unwrap();
                let dot_git = repo.join(".git");
                let is_move = matches!(case, OverflowCase::ClaudeGitDirMoveDuringOverflow);
                let git_move = dot_git.clone();
                let repo_for_git = repo.clone();
                OverflowSetup {
                    _keep: None,
                    harness: HarnessKind::Claude,
                    config: SandboxConfig {
                        git: Some("Boxed <boxed@example.com>".into()),
                        ..Default::default()
                    },
                    seat: None,
                    work_dir: repo,
                    flood_dir: dot_git.clone(),
                    expected_intermediates: vec![dot_git.clone(), bin_dir],
                    hidden_detach: is_move.then(|| {
                        Box::new(move || {
                            fs::rename(&git_move, git_move.with_file_name(".gx")).unwrap();
                            fs::create_dir(&git_move).unwrap();
                        }) as Box<dyn FnOnce()>
                    }),
                    expected_detach_prefix: is_move.then_some(dot_git),
                    post_survive_detach: (!is_move).then(|| {
                        Box::new(move || {
                            run_git(&repo_for_git, &["config", "--local", "user.name", "Host"]);
                        }) as Box<dyn FnOnce()>
                    }),
                }
            }
            OverflowCase::ClaudeNestedHookDirMoveDuringOverflow => {
                let claude = host.home.join(".claude");
                let bin_dir = claude.join("bin");
                fs::create_dir_all(&bin_dir).unwrap();
                let guard_path = bin_dir.join("guard");
                fs::write(&guard_path, "#!/bin/sh\n").unwrap();
                fs::write(
                    claude.join("settings.json"),
                    r#"{"statusLine":{"command":"$CLAUDE_CONFIG_DIR/bin/guard"}}"#,
                )
                .unwrap();
                let bin_move = bin_dir.clone();
                OverflowSetup {
                    _keep: None,
                    harness: HarnessKind::Claude,
                    config: SandboxConfig::default(),
                    seat: None,
                    work_dir: host.work.clone(),
                    flood_dir: claude,
                    expected_intermediates: vec![bin_dir],
                    hidden_detach: Some(Box::new(move || {
                        fs::rename(&bin_move, bin_move.with_file_name("bin.old")).unwrap();
                        fs::create_dir(&bin_move).unwrap();
                    })),
                    expected_detach_prefix: Some(guard_path),
                    post_survive_detach: None,
                }
            }
            OverflowCase::PiRelocatedSibling => {
                let accounts = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
                let pi_auth = fs::canonicalize(accounts.path()).unwrap().join("pi-b");
                let agent_dir = pi_auth.join("agent");
                fs::create_dir_all(&agent_dir).unwrap();
                let settings = agent_dir.join("settings.json");
                fs::write(&settings, r#"{"v":1}"#).unwrap();
                let target = settings.clone();
                OverflowSetup {
                    _keep: Some(accounts),
                    harness: HarnessKind::Pi,
                    config: SandboxConfig {
                        auth_dir: Some(pi_auth),
                        ..Default::default()
                    },
                    seat: Some(SeatMounts {
                        mask_harness_personal: true,
                        ..Default::default()
                    }),
                    work_dir: host.work.clone(),
                    flood_dir: agent_dir.clone(),
                    expected_intermediates: vec![agent_dir],
                    hidden_detach: None,
                    expected_detach_prefix: None,
                    post_survive_detach: Some(Box::new(move || {
                        atomic_replace(&target, r#"{"v":2}"#);
                    })),
                }
            }
        };

        let ready_fifo = setup.work_dir.join("ready.fifo");
        if !ready_fifo.exists() {
            make_fifo(&ready_fifo);
        }
        let ready_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ready_fifo)
            .unwrap();
        let mut ready = BufReader::new(ready_file);
        let script = format!(
            r#"trap '' TERM
printf 'READY\n' > '{ready}'
while IFS= read -r cmd; do
  if [ "$cmd" = ping ]; then printf 'PONG\n' > '{ready}'; fi
done
"#,
            ready = ready_fifo.display()
        );
        let mut sspec = host.sandbox_spec(setup.harness, &script, setup.config, setup.seat);
        sspec.dir = setup.work_dir;
        let prepared = atm_sandbox::prepare(&sspec).unwrap();
        for inter in &setup.expected_intermediates {
            let found = prepared
                .watch_locks
                .iter()
                .find(|w| &w.path == inter)
                .unwrap_or_else(|| {
                    panic!(
                        "missing intermediate {} in {:?}",
                        inter.display(),
                        prepared.watch_locks
                    )
                });
            assert_eq!(
                found.box_path,
                None,
                "intermediate dir {} must not require a mountinfo entry",
                inter.display()
            );
        }
        let (spec, report, _pipe) = launch_real_box(&host, prepared, 30_000);
        let (launcher, agent) = match report {
            Report::Started { launcher, agent } => (launcher, agent),
            Report::Failed { error } => panic!("launch failed: {error}"),
        };
        let guard_launcher = Guarded::hold(launcher);
        let guard_agent = Guarded::hold(agent);
        let launcher_pidfd = open_verified_pidfd(launcher);
        let report_path = spec.lock_kill_report.as_ref().unwrap();

        let line = read_line_or_launcher_exit(&mut ready, &launcher_pidfd, report_path, "READY");
        assert_eq!(line.trim(), "READY");

        let held_launcher = guard_launcher.0.as_ref().unwrap();
        let hidden_detach = setup.hidden_detach;
        let expect_kill = hidden_detach.is_some();
        while_launcher_stopped(held_launcher, launcher.pid, || {
            // Flood sibling renames first so the inotify queue is already full, then (in detach
            // cases) perform the host replace/move so its inotify event is dropped by the kernel.
            flood_sibling_renames(&setup.flood_dir);
            if let Some(action) = hidden_detach {
                action();
            }
        });

        if expect_kill {
            assert!(
                held_launcher.exited(Duration::from_secs(10)).unwrap(),
                "launcher did not kill box when real detach was hidden by IN_Q_OVERFLOW"
            );
            assert!(
                guard_agent
                    .0
                    .as_ref()
                    .unwrap()
                    .exited(Duration::from_secs(10))
                    .unwrap(),
                "boxed agent did not die promptly on detach hidden by IN_Q_OVERFLOW"
            );
            let kill_report: LockKillReport =
                serde_json::from_slice(&fs::read(report_path).unwrap()).unwrap();
            assert_eq!(kill_report.launcher, launcher);
            let prefix = setup.expected_detach_prefix.as_ref().unwrap();
            assert!(
                kill_report
                    .path
                    .as_deref()
                    .is_some_and(|p| p.starts_with(prefix)),
                "expected detached path under {}: {kill_report:?}",
                prefix.display()
            );
            assert!(
                kill_report.reason.contains("mount detached"),
                "unexpected mountinfo detach reason: {kill_report:?}"
            );
        } else {
            // Wait until the launcher has finished draining IN_Q_OVERFLOW and verifying mountinfo
            // (and returned to poll(2)) so the ping/PONG check and subsequent direct detach cannot
            // race ahead of overflow processing.
            wait_launcher_back_in_poll(held_launcher, launcher.pid, report_path);
            {
                let mut pipe = fs::OpenOptions::new()
                    .write(true)
                    .open(&spec.input)
                    .unwrap();
                writeln!(pipe, "ping").unwrap();
            }
            let pong = read_line_or_launcher_exit(&mut ready, &launcher_pidfd, report_path, "PONG");
            assert_eq!(
                pong.trim(),
                "PONG",
                "sibling overflow flood killed intact box"
            );
            assert!(
                !report_path.exists(),
                "no lock-kill report should exist while box is intact"
            );

            // A real host rename afterwards still kills the box immediately via a direct inotify
            // detach ("replaced by rename"), proving overflow was already handled while intact.
            setup.post_survive_detach.unwrap()();
            assert!(held_launcher.exited(Duration::from_secs(10)).unwrap());
            assert!(guard_agent
                .0
                .as_ref()
                .unwrap()
                .exited(Duration::from_secs(10))
                .unwrap());
            let kill_report: LockKillReport =
                serde_json::from_slice(&fs::read(report_path).unwrap()).unwrap();
            assert_eq!(kill_report.launcher, launcher);
            assert!(
                kill_report.reason.contains("replaced by rename")
                    && !kill_report.reason.contains("mount detached")
                    && !kill_report.reason.contains("overflow"),
                "expected direct inotify detach after surviving overflow, got: {kill_report:?}"
            );
        }
    }
}

/// When `/proc/<child_pid>/mountinfo` cannot be verified (no `bwrap` child-pid / mount namespace),
/// a real kernel `IN_Q_OVERFLOW` fails closed and immediately `SIGKILL`s the process.
#[test]
fn overflow_fails_closed_when_mountinfo_cannot_be_verified() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join("login");
    let work = root.join("work");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&work).unwrap();
    let settings = dir.join("settings.json");
    fs::write(&settings, "{}").unwrap();
    let meta = fs::symlink_metadata(&settings).unwrap();
    let ready_fifo = work.join("ready.fifo");
    make_fifo(&ready_fifo);
    let ready_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&ready_fifo)
        .unwrap();
    let mut ready = BufReader::new(ready_file);

    let report_path = root.join("lock-kill.json");
    let spec = Spec {
        dir: work,
        argv: vec![
            "/usr/bin/sh".into(),
            "-c".into(),
            format!(
                "trap '' TERM\necho READY > '{}'\ncat >/dev/null\n",
                ready_fifo.display()
            ),
        ],
        atm_core_home: None,
        input: root.join("in"),
        output: root.join("out"),
        grace_ms: 30_000,
        replacement: None,
        fds: Vec::new(),
        watch_locks: vec![WatchLock {
            path: settings,
            box_path: None,
            dev: meta.dev(),
            ino: meta.ino(),
        }],
        bwrap_mount_sync: false,
        lock_kill_report: Some(report_path.clone()),
        lock_watch_markers: None,
    };
    let json = serde_json::to_string(&spec).unwrap();
    let (report, ran, _pipe) = run_launcher(&json, &root.join("log"), &[], Vec::new());
    assert_eq!(ran.1, Some(0));
    let (launcher, agent) = match report {
        Report::Started { launcher, agent } => (launcher, agent),
        Report::Failed { error } => panic!("launch failed: {error}"),
    };
    let guard_launcher = Guarded::hold(launcher);
    let guard_agent = Guarded::hold(agent);

    let mut line = String::new();
    ready.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "READY");

    let held_launcher = guard_launcher.0.as_ref().unwrap();
    while_launcher_stopped(held_launcher, launcher.pid, || {
        flood_sibling_renames(&dir);
    });

    assert!(
        held_launcher.exited(Duration::from_secs(10)).unwrap(),
        "launcher did not fail closed on unverifiable IN_Q_OVERFLOW"
    );
    assert!(
        guard_agent
            .0
            .as_ref()
            .unwrap()
            .exited(Duration::from_secs(10))
            .unwrap(),
        "agent did not die promptly on unverifiable IN_Q_OVERFLOW"
    );
    let kill_report: LockKillReport =
        serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(kill_report.launcher, launcher);
    assert_eq!(kill_report.path, None);
    assert!(
        kill_report.reason.contains("overflow"),
        "unexpected overflow reason: {kill_report:?}"
    );
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Real `bwrap` + real `atm-launcher` + real `git`: boxed `git add` / `git commit` (which renames
/// `.git/index.lock -> .git/index` and `HEAD.lock -> HEAD`) and boxed `git config --local` (which
/// fails on the read-only lock) keep the box alive, while a host `git config --local` (which
/// atomically replaces `.git/config`) immediately `SIGKILL`s the box in both a normal repo and a
/// linked worktree.
#[test]
fn real_bwrap_kills_box_when_host_git_config_replaces_dot_git_config() {
    for linked_worktree in [false, true] {
        let host = RealBoxHost::new();
        let main_repo = host.home.join("repo");
        fs::create_dir_all(&main_repo).unwrap();
        run_git(&main_repo, &["init", "-b", "main"]);
        fs::write(main_repo.join("README.md"), "init\n").unwrap();
        run_git(&main_repo, &["add", "README.md"]);
        run_git(&main_repo, &["commit", "-m", "initial"]);

        let box_dir = if linked_worktree {
            let wt = host.home.join("wt");
            run_git(
                &main_repo,
                &["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()],
            );
            wt
        } else {
            main_repo.clone()
        };

        let ready_fifo = box_dir.join("ready.fifo");
        make_fifo(&ready_fifo);
        let ready_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&ready_fifo)
            .unwrap();
        let mut ready = BufReader::new(ready_file);

        let script = format!(
            r#"trap '' TERM
printf 'READY\n' > '{ready}'
while IFS= read -r cmd; do
  case "$cmd" in
    commit)
      printf 'change\n' > note.txt
      git add note.txt && git commit -q -m "boxed commit" || {{ printf 'COMMIT_FAIL\n' > '{ready}'; exit 20; }}
      if git config --local user.name Box 2>/dev/null; then printf 'CONFIG_WROTE\n' > '{ready}'; exit 21; fi
      printf 'COMMIT_OK\n' > '{ready}'
      ;;
  esac
done
"#,
            ready = ready_fifo.display(),
        );
        let mut sspec = host.sandbox_spec(
            HarnessKind::Claude,
            &script,
            SandboxConfig {
                git: Some("Boxed <boxed@example.com>".into()),
                ..Default::default()
            },
            None,
        );
        sspec.dir = box_dir.clone();
        let prepared = atm_sandbox::prepare(&sspec).unwrap();
        assert!(
            prepared
                .watch_locks
                .iter()
                .any(|w| w.path == main_repo.join(".git/config")),
            "expected .git/config in watch_locks: {:?}",
            prepared.watch_locks
        );
        if linked_worktree {
            assert!(
                prepared
                    .watch_locks
                    .iter()
                    .any(|w| w.path == box_dir.join(".git")),
                "expected linked worktree .git file in watch_locks: {:?}",
                prepared.watch_locks
            );
        }

        let (spec, report, _pipe) = launch_real_box(&host, prepared, 30_000);
        let (launcher, agent) = match report {
            Report::Started { launcher, agent } => (launcher, agent),
            Report::Failed { error } => panic!("launch failed: {error}"),
        };
        let guard_launcher = Guarded::hold(launcher);
        let guard_agent = Guarded::hold(agent);

        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "READY");

        // Boxed git add + commit + refused git config --local must all keep the box alive.
        {
            let mut pipe = fs::OpenOptions::new()
                .write(true)
                .open(&spec.input)
                .unwrap();
            writeln!(pipe, "commit").unwrap();
        }
        line.clear();
        ready.read_line(&mut line).unwrap();
        assert_eq!(
            line.trim(),
            "COMMIT_OK",
            "linked_worktree={linked_worktree}"
        );

        // Host `git config --local` atomically replaces `.git/config` -> immediate SIGKILL.
        let started_kill = Instant::now();
        run_git(&main_repo, &["config", "--local", "user.name", "Host"]);
        assert!(
            guard_launcher
                .0
                .as_ref()
                .unwrap()
                .exited(Duration::from_secs(10))
                .unwrap(),
            "launcher did not exit promptly after host git config (linked_worktree={linked_worktree})"
        );
        assert!(
            guard_agent
                .0
                .as_ref()
                .unwrap()
                .exited(Duration::from_secs(10))
                .unwrap(),
            "boxed agent did not die promptly after host git config (linked_worktree={linked_worktree})"
        );
        assert!(started_kill.elapsed() < Duration::from_secs(10));
    }
}
