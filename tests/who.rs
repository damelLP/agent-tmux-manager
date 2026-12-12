//! Who is calling, on a socket the test listens on in place of `atmd`. The callers are real `atm` processes,
//! some of them under a launcher.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_core::address::Address;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atm_protocol::{code, WireError};
use atmd::daemon::who::{caller, Accepted, Identity};
use atmd::daemon::Caller;
use atmd::launcher::{Report, Spec};
use atmd::procid::{peer, stat, ProcIdExt};
use atmd::registry::Registry;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::Sandbox;

/// A state folder whose socket the test answers itself.
struct Desk {
    sb: Sandbox,
    listener: UnixListener,
    registry: Registry,
    identity: Identity,
}

impl Desk {
    fn new() -> Desk {
        let sb = Sandbox::new();
        fs::create_dir_all(sb.paths.agents()).unwrap();
        fs::create_dir_all(sb.paths.run()).unwrap();
        let listener = UnixListener::bind(sb.paths.socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let registry = Registry::new(sb.paths.clone());
        Desk {
            sb,
            listener,
            registry,
            identity: Identity::probe(),
        }
    }

    /// The next connection. Retain the peer hold if the kernel needs the fallback.
    fn accept(&self) -> (UnixStream, Accepted) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let accepted = self.identity.accepted(&stream);
                    return (stream, accepted);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "nothing connected");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    }

    /// Like `support::launch`, but the agent is `argv`, run with this desk's state folder, so an `atm` anywhere
    /// below the launcher connects to this desk.
    fn launch(&self, id: &str, argv: &[&str]) -> Record {
        let sb = &self.sb;
        fs::create_dir_all(sb.paths.agent(&agent_id(id))).unwrap();
        let spec = Spec {
            dir: sb.dir.path().to_path_buf(),
            argv: argv.iter().map(|word| word.to_string()).collect(),
            atm_core_home: None,
            input: sb.paths.input(&agent_id(id)),
            output: sb.paths.output(&agent_id(id)),
            grace_ms: 300,
            replacement: None,
            fds: Vec::new(),
            watch_locks: Vec::new(),
            bwrap_mount_sync: false,
            lock_kill_report: None,
            lock_watch_markers: None,
        };
        let mut child = Command::new(env!("CARGO_BIN_EXE_atm-launcher"))
            .env("ATM_CORE_HOME", &sb.paths.root)
            // `Sandbox` kills on drop only what carries this.
            .env("FAKE_LOG", &sb.log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let json = serde_json::to_vec(&spec).unwrap();
        child.stdin.take().unwrap().write_all(&json).unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        child.wait().unwrap();
        let Ok(Report::Started { launcher, agent }) = serde_json::from_str(&line) else {
            panic!("launch of {id} failed: {line}");
        };
        let record = Record {
            id: id.parse().unwrap(),
            harness: "claude".to_owned(),
            model: None,
            effort: None,
            dir: spec.dir,
            wrapper: Vec::new(),
            args: Vec::new(),
            launcher,
            agent,
            input: spec.input,
            output: spec.output,
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: None,
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        };
        self.registry.put(&record).unwrap();
        record
    }
}

/// The `atm` built beside `atmd`, by full path: the one on PATH is the owner's.
fn atm() -> String {
    let exe: PathBuf = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    assert!(exe.is_file(), "{} is missing", exe.display());
    exe.display().to_string()
}

/// The person running this test, as `id` names them: not read the way `atmd` reads it.
fn me() -> Address {
    let id = Command::new("id").arg("-un").output().unwrap();
    assert!(id.status.success());
    Address::Person(String::from_utf8(id.stdout).unwrap().trim().to_owned())
}

const UNKNOWN: &str = "cannot tell who is calling";

/// The refusal, as (code, message).
fn refusal(result: Result<Caller, WireError>) -> (String, String) {
    match result {
        Err(error) => (error.code, error.message),
        Ok(address) => panic!("expected a refusal, got {address:?}"),
    }
}

#[test]
fn a_plain_caller_is_the_person() {
    let desk = Desk::new();
    desk.launch("reviewer", &[&atm(), "stop", "nobody"]);
    // This test made both ends, and it is under no launcher.
    let (ours, _theirs) = UnixStream::pair().unwrap();
    let accepted = desk.identity.accepted(&ours);
    assert_eq!(
        caller(&desk.registry, &ours, &accepted).unwrap().address(),
        me()
    );
}

#[test]
fn a_process_under_a_launcher_is_that_agent() {
    let desk = Desk::new();
    support::launch(&desk.sb, "other", &[]);
    desk.launch("reviewer", &[&atm(), "stop", "nobody"]);
    let (stream, accepted) = desk.accept();
    assert_eq!(
        caller(&desk.registry, &stream, &accepted)
            .unwrap()
            .address(),
        Address::Agent("reviewer".into())
    );
}

#[test]
fn an_orphaned_grandchild_is_still_the_agent() {
    let desk = Desk::new();
    let script = format!("( ( '{}' stop nobody & ) & ); sleep 5", atm());
    let record = desk.launch("reviewer", &["/bin/sh", "-c", &script]);
    let (stream, accepted) = desk.accept();
    let orphan = peer(&stream).unwrap().pid;
    let deadline = Instant::now() + Duration::from_secs(5);
    while stat(orphan).unwrap().ppid != record.launcher.pid {
        assert!(Instant::now() < deadline, "the launcher did not adopt it");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        caller(&desk.registry, &stream, &accepted)
            .unwrap()
            .address(),
        Address::Agent("reviewer".into())
    );
}

#[test]
fn a_reused_launcher_pid_is_not_the_agent() {
    let desk = Desk::new();
    // A plain shell stands for whatever now has a dead launcher's pid.
    let mut shell = Command::new("/bin/sh")
        .args(["-c", &format!("'{}' stop nobody; true", atm())])
        .env("ATM_CORE_HOME", &desk.sb.paths.root)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (stream, accepted) = desk.accept();
    let now = ProcId::of(shell.id()).unwrap();
    let mut record = Record {
        id: "reviewer".parse().unwrap(),
        harness: "claude".to_owned(),
        model: None,
        effort: None,
        dir: desk.sb.dir.path().to_path_buf(),
        wrapper: Vec::new(),
        args: Vec::new(),
        launcher: now,
        agent: now,
        input: desk.sb.paths.input(&agent_id("reviewer")),
        output: desk.sb.paths.output(&agent_id("reviewer")),
        manage: false,
        sandbox: Default::default(),
        unboxed: false,
        grants: Default::default(),
        seat: None,
        started_by: None,
        skills: Vec::new(),
        mcps: Vec::new(),
    };
    desk.registry.put(&record).unwrap();
    let recorded = caller(&desk.registry, &stream, &accepted);
    // The record of an earlier process that had this pid.
    record.launcher.start += 1;
    desk.registry.put(&record).unwrap();
    let reused = caller(&desk.registry, &stream, &accepted);
    drop(stream);
    shell.wait().unwrap();
    assert_eq!(
        recorded.unwrap().address(),
        Address::Agent("reviewer".into())
    );
    assert_eq!(reused.unwrap().address(), me());
}

#[test]
fn an_unreadable_record_refuses_a_caller_with_no_launcher() {
    let desk = Desk::new();
    fs::create_dir_all(desk.sb.paths.agent(&agent_id("bad"))).unwrap();
    fs::write(desk.sb.paths.record(&agent_id("bad")), "{").unwrap();
    // That record might name a launcher above this caller. The refusal names it, so the owner can remove it.
    let (ours, _theirs) = UnixStream::pair().unwrap();
    let accepted = desk.identity.accepted(&ours);
    let named = format!(
        "{UNKNOWN}: cannot read {} (EOF while parsing an object at line 1 column 1); remove that file",
        desk.sb.paths.record(&agent_id("bad")).display()
    );
    assert_eq!(
        refusal(caller(&desk.registry, &ours, &accepted)),
        (code::REFUSED.to_owned(), named)
    );
}

#[test]
fn an_unreadable_record_does_not_hide_a_readable_launcher() {
    let desk = Desk::new();
    fs::create_dir_all(desk.sb.paths.agent(&agent_id("bad"))).unwrap();
    fs::write(desk.sb.paths.record(&agent_id("bad")), "{").unwrap();
    desk.launch("reviewer", &[&atm(), "stop", "nobody"]);
    let (stream, accepted) = desk.accept();
    assert_eq!(
        caller(&desk.registry, &stream, &accepted)
            .unwrap()
            .address(),
        Address::Agent("reviewer".into())
    );
}

#[test]
fn a_launcher_with_no_record_is_refused() {
    let desk = Desk::new();
    desk.launch("reviewer", &[&atm(), "stop", "nobody"]);
    // As it is just after a launcher starts its agent, before `start` has put the record.
    fs::remove_file(desk.sb.paths.record(&agent_id("reviewer"))).unwrap();
    let (stream, accepted) = desk.accept();
    assert_eq!(
        refusal(caller(&desk.registry, &stream, &accepted)),
        (code::REFUSED.to_owned(), UNKNOWN.to_owned())
    );
}

#[test]
fn a_caller_that_has_exited_is_refused() {
    let desk = Desk::new();
    let mut child = Command::new(atm())
        .args(["stop", "nobody"])
        .env("ATM_CORE_HOME", &desk.sb.paths.root)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (stream, accepted) = desk.accept();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        refusal(caller(&desk.registry, &stream, &accepted)),
        (code::REFUSED.to_owned(), UNKNOWN.to_owned())
    );
}

/// A real `bwrap` box around `argv`, with the host's files and this desk's socket in view, as a schedule check
/// box of another daemon has them when that daemon's socket is in a granted folder.
fn boxed(argv: &[&str]) -> Vec<String> {
    let flags = [
        "/usr/bin/bwrap",
        "--die-with-parent",
        "--unshare-pid",
        "--ro-bind",
        "/",
        "/",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--",
    ];
    flags
        .iter()
        .chain(argv)
        .map(|word| word.to_string())
        .collect()
}

#[test]
fn a_boxed_caller_with_no_launcher_is_refused() {
    let desk = Desk::new();
    let argv = boxed(&[&atm(), "stop", "nobody"]);
    // atmd -> bwrap -> command is how another daemon's schedule check runs: no launcher anywhere above it.
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .env("ATM_CORE_HOME", &desk.sb.paths.root)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (stream, accepted) = desk.accept();
    let got = caller(&desk.registry, &stream, &accepted);
    drop(stream);
    child.wait().unwrap();
    let (kind, message) = refusal(got);
    assert_eq!(kind, code::REFUSED);
    assert!(
        message.starts_with(&format!(
            "{UNKNOWN}: it runs in a bwrap box that no agent of this daemon started"
        )),
        "{message}"
    );
}

#[test]
fn a_boxed_process_under_a_launcher_is_still_that_agent() {
    let desk = Desk::new();
    let argv = boxed(&[&atm(), "stop", "nobody"]);
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    // launcher -> bwrap -> bwrap -> atm: the recorded launcher above the box wins.
    desk.launch("reviewer", &argv);
    let (stream, accepted) = desk.accept();
    assert_eq!(
        caller(&desk.registry, &stream, &accepted)
            .unwrap()
            .address(),
        Address::Agent("reviewer".into())
    );
}
