//! The stand-in over its socket, as `atm chat` reaches it.

use atm_cli::client::{self, CallError};
use atm_core::paths::Paths;
use atm_protocol::{
    code, Answer, Ended, Interrupted, MeResult, Sent, StatusLine, StopResult, TraceLine, TurnEnd,
    Work,
};
use serde_json::json;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);

struct StandIn {
    child: Child,
    socket: PathBuf,
    _home: tempfile::TempDir,
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start() -> StandIn {
    let home = tempfile::tempdir().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_atm-standin"))
        .env("ATM_CORE_HOME", home.path())
        .env("USER", "tester")
        .env("ATM_STANDIN_BEAT_MS", "30")
        .env("ATM_STANDIN_HOLD_MS", "400")
        .spawn()
        .unwrap();
    let socket = Paths::at(home.path()).socket();
    let deadline = Instant::now() + WAIT;
    while client::call(&socket, "me", json!({}), WAIT).is_err() {
        assert!(Instant::now() < deadline, "the stand-in did not come up");
        thread::sleep(Duration::from_millis(20));
    }
    StandIn {
        child,
        socket,
        _home: home,
    }
}

fn status(s: &StandIn) -> StatusLine {
    serde_json::from_value(client::call(&s.socket, "status", json!({}), WAIT).unwrap()).unwrap()
}

#[test]
fn refuses_to_run_without_a_private_home() {
    let out = Command::new(env!("CARGO_BIN_EXE_atm-standin"))
        .env_remove("ATM_CORE_HOME")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ATM_CORE_HOME"));
}

#[test]
fn speaks_the_protocol() {
    let s = start();
    let me: MeResult =
        serde_json::from_value(client::call(&s.socket, "me", json!({}), WAIT).unwrap()).unwrap();
    assert_eq!(
        me,
        MeResult::Person {
            address: "@tester".into()
        }
    );
    assert_eq!(status(&s).agents.len(), 7);

    // A waiting send to an idle agent: the first line, then its final text.
    let mut lines = client::open(
        &s.socket,
        "send",
        json!({"to": "pi-1", "body": "hi", "wait": true}),
        WAIT,
    )
    .unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert!(sent.waiting);
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let reply = answer.reply.unwrap();
    assert!(reply.final_text && reply.reply_to == Some(sent.id));

    // Interrupt: the trace says who, and the agent stays listed and idle.
    let mut trace = client::open(
        &s.socket,
        "trace",
        json!({"id": "reviewer", "follow": true}),
        WAIT,
    )
    .unwrap();
    let r: Interrupted = serde_json::from_value(
        client::call(&s.socket, "interrupt", json!({"id": "reviewer"}), WAIT).unwrap(),
    )
    .unwrap();
    assert!(r.held_until.is_some());
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "no interrupted line");
        let line: TraceLine =
            serde_json::from_value(trace.next(Some(WAIT)).unwrap().unwrap()).unwrap();
        if let TraceLine::Ended(TurnEnd {
            how: Ended::Interrupted { by },
            ..
        }) = line
        {
            assert_eq!(by.to_string(), "@tester");
            break;
        }
    }
    let reviewer = status(&s)
        .agents
        .into_iter()
        .find(|a| a.id == "reviewer")
        .unwrap();
    assert_eq!(reviewer.work, Work::Idle);
    assert!(reviewer.hold.is_some());

    // Refusals come back as plain errors.
    match client::call(&s.socket, "interrupt", json!({"id": "builder-i12"}), WAIT) {
        Err(CallError::Daemon(e)) => assert!(
            e.message.contains("codex cannot end a turn"),
            "{}",
            e.message
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn stop_removes_the_agent_and_answers_waiting_senders() {
    let s = start();
    let mut lines = client::open(
        &s.socket,
        "send",
        json!({"to": "designer3", "body": "still waiting", "wait": true}),
        WAIT,
    )
    .unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let mut statuses = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let before: StatusLine =
        serde_json::from_value(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert!(before.agents.iter().any(|a| a.id == "designer3"));

    let stop = |id| client::call(&s.socket, "stop", json!({"id": id}), WAIT);
    let result: StopResult = serde_json::from_value(stop("designer3").unwrap()).unwrap();
    assert_eq!(result.id, "designer3");
    assert!(result.was_running && result.schedules.is_none());
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "no updated status after stop");
        let after: StatusLine =
            serde_json::from_value(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap();
        if !after.agents.iter().any(|a| a.id == "designer3") {
            assert_eq!(after.agents.len(), before.agents.len() - 1);
            break;
        }
    }
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let notice = answer.reply.unwrap();
    assert!(notice.notice && notice.reply_to == Some(sent.id));
    assert_eq!(notice.body, "designer3 stopped before answering");
    assert!(matches!(stop("designer3"), Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND));
}

#[test]
fn a_follower_that_stops_reading_delays_nobody() {
    let s = start();
    // Opened and never read, while the agents keep the status changing.
    let _stuck = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let _stuck_trace = client::open(
        &s.socket,
        "trace",
        json!({"id": "builder-i12", "follow": true, "turns": 9}),
        WAIT,
    )
    .unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let asked = Instant::now();
        status(&s);
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "a call took {:?}",
            asked.elapsed()
        );
        thread::sleep(Duration::from_millis(100));
    }
}
