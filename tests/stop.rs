//! `stop`, tested on agents launched directly, without `start` and without a watcher.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::CallError;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atmd::procid::{Held, ProcIdExt};
use atmd::registry::Registry;
use serde_json::{json, Value};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use support::{launch, Sandbox};

fn stop(sb: &Sandbox, id: &str) -> Result<Value, CallError> {
    sb.call("stop", json!({ "id": id }))
}

fn stopped(id: &str, was_running: bool) -> Value {
    json!({ "id": id, "was_running": was_running })
}

/// The daemon's error, as (code, message).
fn refusal(result: Result<Value, CallError>) -> (String, String) {
    match result {
        Err(CallError::Daemon(error)) => (error.code, error.message),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn gone(id: ProcId) -> bool {
    ProcId::of(id.pid) != Some(id)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn signal(id: ProcId, signal: i32) {
    Held::open(id)
        .unwrap()
        .expect("still running")
        .signal(signal)
        .unwrap();
}

/// The child the fake harness started, once it has logged it. With `FAKE_IGNORE_TERM` the log line also
/// proves the trap is already set.
fn logged_child(sb: &Sandbox) -> ProcId {
    until("the child in the log", || !sb.logged("child").is_empty());
    ProcId::of(sb.logged("child")[0].parse().unwrap()).unwrap()
}

fn entry_exists(sb: &Sandbox, id: &str) -> bool {
    sb.paths.record(&agent_id(id)).exists()
}

#[test]
fn stop_ends_launcher_and_agent_and_entry() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[]);
    let _atmd = sb.atmd(&[]);
    assert_eq!(stop(&sb, "x").unwrap(), stopped("x", true));
    assert!(gone(record.launcher) && gone(record.agent));
    assert!(!entry_exists(&sb, "x") && !record.input.exists());
    assert!(record.output.exists());
}

#[test]
fn stop_unknown_id() {
    let sb = Sandbox::new();
    let real = launch(&sb, "real", &[]);
    let _atmd = sb.atmd(&[]);
    assert_eq!(
        refusal(stop(&sb, "ghost")),
        ("not_found".to_owned(), "no agent 'ghost'".to_owned())
    );
    // An id that is not a valid name can have no entry, and must not be used as a path.
    let outside = sb.paths.root.join("x");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::copy(
        sb.paths.record(&agent_id("real")),
        outside.join("record.json"),
    )
    .unwrap();
    assert_eq!(refusal(stop(&sb, "../x")).0, "not_found");
    assert!(outside.join("record.json").exists());
    assert!(!gone(real.launcher) && !gone(real.agent));
}

#[test]
fn stop_kills_a_setsid_grandchild() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[("FAKE_CHILD", "setsid")]);
    let child = logged_child(&sb);
    let _atmd = sb.atmd(&[]);
    assert_eq!(stop(&sb, "x").unwrap(), stopped("x", true));
    assert!(gone(child) && gone(record.launcher) && gone(record.agent));
}

#[test]
fn stop_when_agent_ignores_term() {
    let sb = Sandbox::new();
    let record = launch(
        &sb,
        "x",
        &[("FAKE_IGNORE_TERM", "1"), ("FAKE_CHILD", "plain")],
    );
    let child = logged_child(&sb);
    let _atmd = sb.atmd(&[]);
    let asked = Instant::now();
    assert_eq!(stop(&sb, "x").unwrap(), stopped("x", true));
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert!(gone(child) && gone(record.launcher) && gone(record.agent));
    assert!(!entry_exists(&sb, "x"));
}

#[test]
fn second_stop_of_a_busy_id_is_refused() {
    let sb = Sandbox::new();
    launch(
        &sb,
        "x",
        &[("FAKE_IGNORE_TERM", "1"), ("FAKE_CHILD", "plain")],
    );
    logged_child(&sb);
    let _atmd = sb.atmd(&[]);
    // The first stop takes at least the launcher's 300 ms of grace; the second arrives inside it.
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| stop(&sb, "x"));
        thread::sleep(Duration::from_millis(100));
        let second = stop(&sb, "x");
        (first.join().unwrap(), second)
    });
    assert_eq!(first.unwrap(), stopped("x", true));
    assert_eq!(
        refusal(second),
        ("conflict".to_owned(), "x is busy".to_owned())
    );
}

#[test]
fn stop_without_launcher() {
    let sb = Sandbox::new();
    // Publish the record after reload so only stop sees it.
    let mut atmd = sb.atmd(&[]);
    let record = launch(&sb, "x", &[("FAKE_CHILD", "plain")]);
    let child = logged_child(&sb);
    // A killed launcher takes the agent with it. What the agent started is then in a session with nobody
    // left to prove it is ours: stop removes the entry and leaves that process alone.
    signal(record.launcher, libc::SIGKILL);
    until("launcher and agent to end", || {
        gone(record.launcher) && gone(record.agent)
    });
    assert_eq!(stop(&sb, "x").unwrap(), stopped("x", false));
    assert!(!entry_exists(&sb, "x"));
    assert_eq!(ProcId::of(child.pid), Some(child));
    atmd.child.kill().unwrap();
    atmd.child.wait().unwrap();
    let expected = format!(
        "atmd: x: leftover processes in session {} cannot be verified as this agent's; left alone",
        record.launcher.pid
    );
    assert!(atmd.stderr().contains(&expected));
}

#[test]
fn stale_entry_spares_the_stranger() {
    let sb = Sandbox::new();
    let mut sleep = Command::new("sleep").arg("30").spawn().unwrap();
    let real = ProcId::of(sleep.id()).unwrap();
    let stale = ProcId {
        pid: real.pid,
        start: real.start + 1,
    };
    let record = Record {
        id: "x".parse().unwrap(),
        harness: "claude".to_owned(),
        model: None,
        effort: None,
        dir: sb.dir.path().to_path_buf(),
        wrapper: Vec::new(),
        args: Vec::new(),
        launcher: stale,
        agent: stale,
        input: sb.paths.input(&agent_id("x")),
        output: sb.paths.output(&agent_id("x")),
        manage: false,
        sandbox: Default::default(),
        unboxed: false,
        grants: Default::default(),
        seat: None,
        started_by: None,
        skills: Vec::new(),
        mcps: Vec::new(),
    };
    let _atmd = sb.atmd(&[]);
    Registry::new(sb.paths.clone()).put(&record).unwrap();
    let result = stop(&sb, "x");
    let still_running = ProcId::of(real.pid) == Some(real);
    sleep.kill().unwrap();
    sleep.wait().unwrap();
    assert_eq!(result.unwrap(), stopped("x", false));
    assert!(still_running);
    assert!(!entry_exists(&sb, "x"));
}

/// Takes `LAUNCHER_WAIT` (20 s): run with `cargo test --test stop -- --ignored`.
#[test]
#[ignore]
fn stop_a_frozen_launcher() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[("FAKE_CHILD", "plain")]);
    let child = logged_child(&sb);
    let _atmd = sb.atmd(&[]);
    signal(record.launcher, libc::SIGSTOP);
    assert_eq!(stop(&sb, "x").unwrap(), stopped("x", true));
    // The session is swept while the frozen launcher still proves it is ours, so the child goes too.
    assert!(gone(record.launcher) && gone(record.agent) && gone(child));
    assert!(!entry_exists(&sb, "x"));
}
