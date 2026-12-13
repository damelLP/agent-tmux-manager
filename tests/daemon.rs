#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::CallError;
use atm_core::limits::MAX_LINE;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{alive, gone_within, Atmd, Sandbox};

#[test]
fn second_daemon_refuses() {
    let sandbox = Sandbox::new();
    let _first = sandbox.atmd(&[]);
    let second = spawn_daemon(&sandbox, &[]);
    let (status, stderr) = wait_for_exit(second);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("atmd: "), "{stderr}");
    assert!(stderr.contains("already running"), "{stderr}");
    assert_unknown_method(&sandbox);
}

#[test]
fn atmd_starts_with_an_empty_store() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let metadata = fs::metadata(sandbox.paths.log()).unwrap();
    assert_eq!(metadata.len(), 0);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
}

#[test]
fn missing_bwrap_flags_are_reported_at_startup() {
    for (missing, warning) in [
        ("", ""),
        ("--ro-bind-fd", "atmd: bwrap lacks --ro-bind-fd: install bubblewrap 0.10 or newer (apt install bubblewrap)\n"),
        ("--json-status-fd", "atmd: bwrap lacks --json-status-fd: install bubblewrap 0.10 or newer (apt install bubblewrap)\n"),
        ("--size", "atmd: bwrap lacks --size (needed for scheduled checks): install bubblewrap 0.7 or newer (apt install bubblewrap)\n"),
    ] {
        let sandbox = Sandbox::new();
        let daemon = sandbox.atmd(&[("FAKE_BWRAP_MISSING_FLAG", missing)]);
        // SAFETY: daemon is our unreaped child, so its pid cannot be reused.
        assert_eq!(unsafe { libc::kill(daemon.child.id() as i32, libc::SIGTERM) }, 0);
        let (status, stderr) = wait_for_exit(daemon);
        assert!(status.success(), "{status}: {stderr}");
        assert_eq!(stderr, warning);
    }
}

#[test]
fn a_damaged_store_stops_atmd() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.paths.messages()).unwrap();
    let log = sandbox.paths.log();
    fs::write(&log, "not json\nanother line\n").unwrap();
    let (status, stderr) = wait_for_exit(spawn_daemon(&sandbox, &[]));
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(log.to_str().unwrap()), "{stderr}");
}

#[test]
fn liveness_helpers_notice_daemon_exit() {
    let sandbox = Sandbox::new();
    let daemon = sandbox.atmd(&[]);
    let pid = daemon.child.id();
    assert!(alive(pid));
    assert!(!gone_within(pid, Duration::ZERO));
    drop(daemon);
    assert!(gone_within(pid, Duration::from_secs(5)));
}

#[test]
fn term_and_int_wake_the_idle_daemon_and_remove_the_socket() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let sandbox = Sandbox::new();
        let daemon = sandbox.atmd(&[]);
        // SAFETY: daemon is our unreaped child, so its pid cannot be reused.
        assert_eq!(unsafe { libc::kill(daemon.child.id() as i32, signal) }, 0);
        let (status, stderr) = wait_for_exit(daemon);
        assert!(status.success(), "{status}: {stderr}");
        assert!(!sandbox.paths.socket().exists());
    }
}

#[test]
fn atmd_takes_no_arguments() {
    let sandbox = Sandbox::new();
    let (status, stderr) = wait_for_exit(spawn_daemon(&sandbox, &["unexpected"]));
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("atmd: "), "{stderr}");
    assert!(!sandbox.paths.socket().exists());
}

fn spawn_daemon(sandbox: &Sandbox, args: &[&str]) -> Atmd {
    Atmd {
        child: Command::new(env!("CARGO_BIN_EXE_atmd"))
            .args(args)
            .env("ATM_CORE_HOME", &sandbox.paths.root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    }
}

fn wait_for_exit(mut daemon: Atmd) -> (ExitStatus, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            return (status, daemon.stderr());
        }
        assert!(Instant::now() < deadline, "atmd did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stale_socket_is_replaced() {
    let sandbox = Sandbox::new();
    fs::create_dir(&sandbox.paths.root).unwrap();
    fs::create_dir(sandbox.paths.run()).unwrap();
    fs::write(sandbox.paths.socket(), "leftover").unwrap();
    let _daemon = sandbox.atmd(&[]);
    assert_unknown_method(&sandbox);
}

#[test]
fn socket_is_private() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(sandbox.paths.socket()), 0o600);
    assert_eq!(mode(sandbox.paths.run()), 0o700);
    assert_eq!(mode(sandbox.paths.root.clone()), 0o700);
    assert!(sandbox.paths.agents().is_dir());
}

fn assert_unknown_method(sandbox: &Sandbox) {
    match sandbox.call("nope", json!({})) {
        Err(CallError::Daemon(error)) => assert_eq!(error.code, "unknown_method"),
        other => panic!("expected unknown_method, got {other:?}"),
    }
}

#[test]
fn unknown_method() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    assert_unknown_method(&sandbox);
}

#[test]
fn version_names_what_the_daemon_and_the_client_were_built_from() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let reply = sandbox.call("version", json!({})).unwrap();
    assert_eq!(reply["version"], env!("CARGO_PKG_VERSION"));
    // Whether this build names a commit or not, the daemon and this test were built alike.
    let commit = atm_core::build::commit();
    assert_eq!(reply.get("commit").and_then(Value::as_str), commit);

    let built = atm_core::build::describe(env!("CARGO_PKG_VERSION"), commit);
    let printed = sandbox.atm(&["version"]);
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8_lossy(&printed.stdout),
        format!("atm {built}\natmd {built}\n")
    );
    let flag = sandbox.atm(&["--version"]);
    assert_eq!(
        String::from_utf8_lossy(&flag.stdout),
        format!("atm {built}\n")
    );
}

fn raw_request(sandbox: &Sandbox, request: &[u8]) -> Value {
    let mut socket = UnixStream::connect(sandbox.paths.socket()).unwrap();
    let timeout = Some(Duration::from_secs(5));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    socket.write_all(request).unwrap();
    socket.shutdown(Shutdown::Write).unwrap();
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    assert!(reply.ends_with('\n'), "incomplete reply: {reply:?}");
    serde_json::from_str(&reply).unwrap()
}

#[test]
fn a_refused_send_gets_one_reply_line() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let mut stream = UnixStream::connect(sandbox.paths.socket()).unwrap();
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout).unwrap();
    stream.set_write_timeout(timeout).unwrap();
    writeln!(
        stream,
        "{}",
        json!({
            "id": "test",
            "method": "send",
            "params": {"to": "reviewer", "body": "hello"}
        })
    )
    .unwrap();

    let mut lines = BufReader::new(stream).lines();
    let line: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(
        line,
        json!({"id": "test", "error": {"code": "not_found", "message": "no agent 'reviewer' is running"}})
    );
    assert!(lines.next().is_none());
}

#[test]
fn bad_json_gets_invalid_params() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let reply = raw_request(&sandbox, b"not json\n");
    assert_eq!(reply["id"], "");
    assert_eq!(reply["error"]["code"], "invalid_params");
}

#[test]
fn invalid_method_params_preserve_the_request_id() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    for method in ["start", "stop"] {
        let line = format!("{{\"id\":\"test\",\"method\":\"{method}\",\"params\":{{}}}}\n");
        let reply = raw_request(&sandbox, line.as_bytes());
        assert_eq!(reply["id"], "test");
        assert_eq!(reply["error"]["code"], "invalid_params");
    }
}

#[test]
fn request_line_limit_includes_the_newline() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let mut line = br#"{"id":"test","method":"nope"}"#.to_vec();
    line.resize(MAX_LINE - 1, b' ');
    line.push(b'\n');
    let reply = raw_request(&sandbox, &line);
    assert_eq!(reply["id"], "test");
    assert_eq!(reply["error"]["code"], "unknown_method");

    line.insert(line.len() - 1, b' ');
    let reply = raw_request(&sandbox, &line);
    assert_eq!(reply["id"], "");
    assert_eq!(reply["error"]["code"], "invalid_params");
}
