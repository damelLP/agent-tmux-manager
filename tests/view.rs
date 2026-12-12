//! status, trace, interrupt and seen through a real `atmd` and the scripted fake agent. The test is the person.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::{self, CallError, Lines};
use atm_core::address::Address;
use atm_core::message::Message;
use atm_protocol::{code, AgentStatus, Ended, StatusLine, TraceLine, Work};
use serde_json::{json, Value};
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{Atmd, Sandbox};

const WAIT: Duration = Duration::from_secs(10);

struct Desk {
    sb: Sandbox,
    atmd: Option<Atmd>,
}

impl Desk {
    fn new(env: &[(&str, &str)]) -> Desk {
        let sb = Sandbox::scripted();
        let atmd = Some(sb.atmd(env));
        Desk { sb, atmd }
    }

    /// Kills `atmd` and starts it again on the same state folder. The agents keep running.
    fn restart(&mut self) {
        self.atmd = None;
        self.atmd = Some(self.sb.atmd(&[]));
    }

    fn start(&self, id: &str, args: &[&str]) {
        let mut argv = vec!["start", id];
        argv.extend_from_slice(args);
        let output = self.sb.atm(&argv);
        assert!(
            output.status.success(),
            "atm {argv:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Sends without waiting; the stored id.
    fn post(&self, to: &str, body: &str) -> String {
        let sent = self.sb.call("send", json!({"to": to, "body": body}));
        sent.unwrap()["id"].as_str().unwrap().to_owned()
    }

    /// Sends and waits for the answer.
    fn ask(&self, to: &str, body: &str) -> Message {
        let params = json!({"to": to, "body": body, "wait": true});
        let mut lines = client::open(&self.sb.paths.socket(), "send", params, WAIT).unwrap();
        lines.next(Some(WAIT)).unwrap().unwrap();
        let answer = lines.next(Some(WAIT)).unwrap().unwrap();
        serde_json::from_value(answer["reply"].clone()).unwrap()
    }

    fn entered(&self, gate: &str) {
        until(gate, || {
            self.sb.dir.path().join(format!("{gate}.entered")).is_file()
        });
    }

    fn release(&self, gate: &str) {
        fs::write(self.sb.dir.path().join(format!("{gate}.release")), "").unwrap();
    }

    /// Call once the fake is at a gate. Its output stays fixed until we release it, but the
    /// worker may still be saving the output it has already made visible in status and trace.
    fn wait_for_checkpoint(&self, id: &str) {
        let id = support::agent_id(id);
        let registry = atmd::registry::Registry::new(self.sb.paths.clone());
        let record = registry.get(&id).unwrap().unwrap();
        let output_len = fs::metadata(&record.output).unwrap().len();
        let delivery = self.sb.paths.delivery(&id);
        until("delivery to checkpoint the held turn's output", || {
            let saved: Value = serde_json::from_slice(&fs::read(&delivery).unwrap()).unwrap();
            saved["offset"].as_u64() == Some(output_len)
        });
    }

    fn status(&self) -> StatusLine {
        serde_json::from_value(self.sb.call("status", json!({})).unwrap()).unwrap()
    }

    fn agent(&self, id: &str) -> AgentStatus {
        let status = self.status();
        status
            .agents
            .into_iter()
            .find(|a| a.id == id)
            .unwrap_or_else(|| panic!("no {id} in status"))
    }

    fn context(&self, id: &str) -> (Option<u8>, Option<u64>, Option<u64>) {
        let agent = self.agent(id);
        (agent.context, agent.context_tokens, agent.context_window)
    }

    /// Every line of `trace`, up to its end.
    fn trace(&self, params: Value) -> Vec<TraceLine> {
        let mut lines = client::open(&self.sb.paths.socket(), "trace", params, WAIT).unwrap();
        let mut all = Vec::new();
        loop {
            let line: TraceLine =
                serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
            let end = line == TraceLine::End(true);
            all.push(line);
            if end {
                return all;
            }
        }
    }

    fn refusal(&self, method: &str, params: Value) -> (String, String) {
        match self.sb.call(method, params) {
            Err(CallError::Daemon(error)) => (error.code, error.message),
            other => panic!("expected a refusal of {method}, got {other:?}"),
        }
    }

    /// What the fake agents logged: each command they ran is `-> CODE: OUTPUT`.
    fn log(&self) -> String {
        fs::read_to_string(&self.sb.log).unwrap_or_default()
    }
}

fn person() -> Address {
    let output = Command::new("id").arg("-un").output().unwrap();
    Address::Person(String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn next_line(lines: &mut Lines) -> TraceLine {
    serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap()
}

/// A turn's start and end only: the fake reports no steps. The run's name, first, is left out.
fn shape(lines: &[TraceLine]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| !matches!(line, TraceLine::Run(_)))
        .map(|line| match line {
            TraceLine::Turn(t) => format!("turn {} {:?}", t.turn, t.message),
            TraceLine::Step(s) => format!("step {}", s.n),
            TraceLine::Ended(e) => format!("ended {} {:?}", e.turn, e.how),
            TraceLine::Live(_) => "live".into(),
            TraceLine::End(_) => "end".into(),
            TraceLine::Run(_) => "run".into(),
            TraceLine::Cut { turn, left_out } => format!("cut {turn} {left_out}"),
        })
        .collect()
}

#[test]
fn status_follows_the_running_seats_current_lead_and_manage_flag() {
    let desk = Desk::new(&[]);
    desk.sb
        .call("seat.new", json!({"name": "reviewer", "lead": "absent"}))
        .unwrap();
    desk.start("reviewer", &["--seat", "reviewer"]);
    desk.start("worker", &[]);
    let reviewer = desk.agent("reviewer");
    assert_eq!(reviewer.lead.as_deref(), Some("absent"));
    assert!(!reviewer.manage);
    let worker = desk.agent("worker");
    assert!(worker.lead.is_none());
    assert!(!worker.manage);

    let mut lines = client::open(
        &desk.sb.paths.socket(),
        "status",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();
    let settings = |lines: &mut Lines| {
        let value = lines.next(Some(WAIT)).unwrap().unwrap();
        let snapshot: StatusLine = serde_json::from_value(value).unwrap();
        let reviewer = snapshot
            .agents
            .into_iter()
            .find(|a| a.id == "reviewer")
            .unwrap();
        (reviewer.lead, reviewer.manage)
    };
    assert_eq!(settings(&mut lines), (Some("absent".into()), false));
    desk.sb
        .call("seat.update", json!({"name": "reviewer", "lead": "worker"}))
        .unwrap();
    assert_eq!(settings(&mut lines), (Some("worker".into()), false));
    desk.sb
        .call("seat.update", json!({"name": "reviewer", "manage": true}))
        .unwrap();
    assert_eq!(settings(&mut lines), (Some("worker".into()), true));
    desk.sb
        .call("seat.update", json!({"name": "reviewer", "lead": null}))
        .unwrap();
    assert_eq!(settings(&mut lines), (None, true));
}

#[test]
fn status_follows_section_names_for_stopped_seats() {
    let desk = Desk::new(&[]);
    desk.sb
        .call("seat.new", json!({"name": "reviewer"}))
        .unwrap();
    let mut lines = client::open(
        &desk.sb.paths.socket(),
        "status",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();
    let next = |lines: &mut Lines| {
        let value = lines.next(Some(WAIT)).unwrap().unwrap();
        let status: StatusLine = serde_json::from_value(value).unwrap();
        assert!(status.agents.is_empty());
        status.section_names
    };
    assert!(next(&mut lines).is_empty());
    desk.sb
        .call(
            "seat.update",
            json!({"name": "reviewer", "section": "Code review"}),
        )
        .unwrap();
    assert_eq!(
        next(&mut lines),
        [("reviewer".into(), "Code review".into())].into()
    );
    desk.sb
        .call("seat.update", json!({"name": "reviewer", "section": null}))
        .unwrap();
    assert!(next(&mut lines).is_empty());
}

#[test]
fn status_never_pairs_a_replacement_record_with_the_previous_runs_worker() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    desk.post("a", "work 5000 ; say done");
    until("a's live turn", || desk.agent("a").work != Work::Idle);

    // Model the moment a new record is published while the old endpoint is still registered.
    let registry = atmd::registry::Registry::new(desk.sb.paths.clone());
    let record = registry.get(&support::agent_id("a")).unwrap().unwrap();
    let mut replacement = record.clone();
    replacement.launcher.start += 1;
    replacement.model = Some("replacement".into());
    registry.put(&replacement).unwrap();
    let status = desk.agent("a");
    registry.put(&record).unwrap();

    assert_eq!(status.model.as_deref(), Some("replacement"));
    assert_eq!(status.work, Work::Idle);
    assert!(!status.interrupt);
}

#[test]
fn status_shows_the_turn_its_start_and_sender_then_idle() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude", "--model", "haiku"]);
    let idle = desk.agent("a");
    assert_eq!(idle.work, Work::Idle);
    assert_eq!(idle.model.as_deref(), Some("haiku"));
    assert!(idle.dir.is_some(), "a person sees the folder");

    let before = now_ms();
    let id = desk.post("a", "work 1500 ; say done");
    until("a to be working", || desk.agent("a").work != Work::Idle);
    let Work::Working {
        since,
        message,
        from,
        ..
    } = desk.agent("a").work
    else {
        unreachable!()
    };
    assert!(since >= before && since <= now_ms(), "{since}");
    assert_eq!(message, Some(id));
    assert_eq!(from, Some(person()));
    until("a to be idle", || desk.agent("a").work == Work::Idle);
}

#[test]
fn a_turn_keeps_its_start_across_a_daemon_restart_and_the_trace_has_it_once() {
    let mut desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    let first = desk.ask("a", "say one");
    let id = desk.post("a", "gate second ; say two");
    desk.entered("second");
    desk.wait_for_checkpoint("a");
    let working = desk.agent("a").work;
    assert!(matches!(&working, Work::Working { message: Some(m), .. } if m == &id));
    desk.restart();
    until("the restarted worker to show the turn", || {
        desk.agent("a").work != Work::Idle
    });
    assert_eq!(
        desk.agent("a").work,
        working,
        "the same since, message and sender"
    );
    desk.release("second");
    until("the second turn to end", || {
        desk.agent("a").work == Work::Idle
    });

    let lines = desk.trace(json!({"id": "a", "turns": 5}));
    assert_eq!(
        shape(&lines),
        [
            format!("turn 1 {:?}", first.reply_to.map(String::from)),
            format!("ended 1 {:?}", Ended::Answered),
            format!("turn 2 {:?}", Some(id)),
            format!("ended 2 {:?}", Ended::Answered),
            "end".to_owned()
        ]
    );
    // By default, the latest turn alone; `before` reads back.
    assert_eq!(shape(&desk.trace(json!({"id": "a"}))).len(), 3);
    assert_eq!(
        shape(&desk.trace(json!({"id": "a", "before": 2}))),
        [
            format!("turn 1 {:?}", first.reply_to.map(String::from)),
            format!("ended 1 {:?}", Ended::Answered),
            "end".to_owned()
        ]
    );
}

#[test]
fn a_followed_trace_goes_live_and_ends_when_the_agent_stops() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    let params = json!({"id": "a", "follow": true});
    let mut lines = client::open(&desk.sb.paths.socket(), "trace", params, WAIT).unwrap();
    assert!(matches!(next_line(&mut lines), TraceLine::Run(_)));
    assert_eq!(next_line(&mut lines), TraceLine::Live(true));
    let id = desk.post("a", "work 5000 ; say never");
    let TraceLine::Turn(turn) = next_line(&mut lines) else {
        panic!("a turn first")
    };
    assert_eq!((turn.turn, turn.message), (1, Some(id)));
    assert_eq!(desk.sb.call("stop", json!({"id": "a"})).unwrap()["id"], "a");
    let TraceLine::Ended(ended) = next_line(&mut lines) else {
        panic!("the turn's end")
    };
    assert_eq!(ended.how, Ended::Stopped);
    assert_eq!(next_line(&mut lines), TraceLine::End(true));
}

#[test]
fn followers_that_stop_reading_hold_nothing_up() {
    let desk = Desk::new(&[("ATM_CORE_FOLLOW_WRITE_MS", "200")]);
    desk.start("a", &["--harness", "claude"]);
    // Two followers that never read.
    let socket = desk.sb.paths.socket();
    let _status = client::open(&socket, "status", json!({"follow": true}), WAIT).unwrap();
    let _trace = client::open(&socket, "trace", json!({"id": "a", "follow": true}), WAIT).unwrap();
    let mut status = client::open(&socket, "status", json!({"follow": true}), WAIT).unwrap();
    let started = Instant::now();
    for n in 0..5 {
        assert_eq!(desk.ask("a", &format!("say {n}")).body, n.to_string());
    }
    assert!(started.elapsed() < WAIT);
    // A follower that reads sees the latest.
    let mut latest = None;
    while let Ok(Some(line)) = status.next(Some(Duration::from_millis(300))) {
        latest = Some(serde_json::from_value::<StatusLine>(line).unwrap());
    }
    assert_eq!(latest.unwrap().agents[0].work, Work::Idle);
}

/// atmd's resident memory, in KiB.
fn rss(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[test]
fn slow_conversation_followers_cost_a_send_nothing() {
    // One malloc arena: with one per busy thread (glibc's default), how freed memory scatters over them moves
    // atmd's resident size by several MB from run to run under load, more than the followers' cost measured here.
    // What atmd holds still shows.
    let desk = Desk::new(&[("MALLOC_ARENA_MAX", "1")]);
    let pid = desk.atmd.as_ref().unwrap().child.id();
    let socket = desk.sb.paths.socket();
    // Both busy for the whole test: what is sent to them waits in atmd, and no turn runs.
    for id in ["a", "b"] {
        desk.start(id, &["--harness", "claude"]);
        desk.post(id, "work 600000 ; say done");
    }
    until("both busy", || {
        ["a", "b"]
            .iter()
            .all(|id| desk.agent(id).work != Work::Idle)
    });
    let body = "x".repeat(4000);
    // Half to a (the followers' conversation), half to b.
    let send = |n: usize| {
        let started = Instant::now();
        for i in 0..n {
            let to = if i % 2 == 0 { "a" } else { "b" };
            client::call(&socket, "send", json!({"to": to, "body": body}), WAIT).unwrap();
        }
        started.elapsed()
    };
    send(200);
    let before = rss(pid);
    let alone = send(2000);
    let grown_alone = rss(pid).saturating_sub(before);

    // Four followers of a's conversation, each reading a line every two seconds.
    let stop = Arc::new(AtomicBool::new(false));
    let followers: Vec<_> = (0..4)
        .map(|_| {
            let mut lines = client::open(
                &socket,
                "history",
                json!({"with": ["a"], "follow": true, "last": 0}),
                WAIT,
            )
            .unwrap();
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut read = 0;
                while !stop.load(Ordering::Relaxed) {
                    if lines.next(Some(WAIT)).is_ok() {
                        read += 1;
                    }
                    thread::sleep(Duration::from_secs(2));
                }
                read
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(300));
    let before = rss(pid);
    let followed = send(2000);
    let grown_followed = rss(pid).saturating_sub(before);
    stop.store(true, Ordering::Relaxed);
    for follower in followers {
        assert!(follower.join().unwrap() >= 1, "a follower read nothing");
    }
    eprintln!(
        "alone: {alone:?}, +{grown_alone} KiB; followed: {followed:?}, +{grown_followed} KiB"
    );
    // Four followers holding every message (8 MB sent) would add 32 MB; reading from the store costs a few MB of
    // threads and batches, however much is sent.
    assert!(
        grown_followed < grown_alone + 12 * 1024,
        "followed +{grown_followed} KiB, alone +{grown_alone} KiB"
    );
    assert!(
        followed < alone * 2 + Duration::from_secs(1),
        "followed {followed:?}, alone {alone:?}"
    );
}

#[test]
fn a_conversation_follower_that_stops_reading_is_dropped() {
    let desk = Desk::new(&[("ATM_CORE_FOLLOW_WRITE_MS", "200")]);
    desk.start("a", &["--harness", "claude"]);
    let socket = desk.sb.paths.socket();
    let mut stuck = client::open(&socket, "history", json!({"follow": true}), WAIT).unwrap();
    let started = Instant::now();
    let body = "x".repeat(2000);
    for _ in 0..400 {
        client::call(&socket, "send", json!({"to": "a", "body": body}), WAIT).unwrap();
    }
    assert!(started.elapsed() < WAIT, "sending waited on the follower");
    thread::sleep(Duration::from_millis(500));
    // What was buffered can still be read; then atmd has closed the connection instead of waiting on it.
    let mut read = 0;
    loop {
        match stuck.next(Some(Duration::from_secs(2))) {
            Ok(Some(_)) => read += 1,
            Ok(None) => break,
            Err(error) => panic!("still connected after {read} lines: {error}"),
        }
    }
    assert!(read < 400, "it was sent all {read}");
}

#[test]
fn blocked_and_unseen_until_answered_and_shown() {
    let desk = Desk::new(&[("ATM_CORE_WAIT_LIMIT_MS", "300")]);
    desk.start("a", &["--harness", "claude"]);
    let me = person();
    // a asks a blocker of the person; its wait gives up, the question is still owed.
    let reply = desk.ask(
        "a",
        &format!("run $ATM send {me} --blocker 'which file?' ; say asked"),
    );
    assert_eq!(reply.body, "asked");
    let asked = desk.agent("a").blocked;
    assert_eq!(asked.len(), 1);
    // The final text and the blocker, both from a to me, are unseen.
    assert_eq!(desk.agent("a").unseen, 2);

    let answer = json!({"reply_to": asked[0], "body": "a.rs"});
    desk.sb.call("send", answer).unwrap();
    until("the blocker to clear", || {
        desk.agent("a").blocked.is_empty()
    });

    let seen = desk
        .sb
        .call("seen", json!({"with": "a", "up_to": reply.id}))
        .unwrap();
    assert_eq!(seen["unseen"], 0);
    until("unseen to clear", || desk.agent("a").unseen == 0);
    // Backwards is no move.
    let seen = desk
        .sb
        .call("seen", json!({"with": "a", "up_to": asked[0]}))
        .unwrap();
    assert_eq!(seen["unseen"], 0);
    assert_eq!(
        desk.refusal("seen", json!({"with": "a", "up_to": "m999"})),
        (code::NOT_FOUND.to_owned(), "no message m999".to_owned())
    );
    let (refused, _) = desk.refusal("seen", json!({"with": "b", "up_to": reply.id}));
    assert_eq!(refused, code::INVALID_PARAMS);
}

#[cfg(feature = "codex")]
#[test]
fn interrupt_is_refused_plainly() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    let plain = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bin/fake-harness");
    support::copy_executable(&plain, &desk.sb.dir.path().join("bin/codex"));
    desk.start("c", &["--harness", "codex"]);
    let refused = |id: &str| desk.refusal("interrupt", json!({"id": id}));
    assert_eq!(
        refused("a"),
        (
            code::REFUSED.to_owned(),
            "a is idle: no turn to interrupt".to_owned()
        )
    );
    assert_eq!(
        refused("c"),
        (
            code::REFUSED.to_owned(),
            "codex cannot end a turn without ending the agent; c was not interrupted".to_owned()
        )
    );
    assert_eq!(refused("x").0, code::NOT_FOUND);
    // Never a path: an id that is not a name is no agent, wherever it points.
    for id in ["../a", "a/../a", ".."] {
        assert_eq!(refused(id).0, code::NOT_FOUND, "{id}");
        let step = desk.refusal("trace.step", json!({"id": id, "step": 1}));
        assert_eq!(step.0, code::NOT_FOUND, "{id}");
    }
    // The codex agent has no trace either.
    let (refused, message) = desk.refusal("trace.step", json!({"id": "c", "step": 1}));
    assert_eq!(
        (refused.as_str(), message.as_str()),
        (code::REFUSED, "c runs on codex, which atm does not follow")
    );
}

#[test]
fn an_agent_sees_its_peers_as_atm_list_does_and_a_manager_controls_only_its_branch() {
    let desk = Desk::new(&[("FAKE_CLAUDE_CONTEXT", "1")]);
    desk.sb
        .call("seat.new", json!({"name": "chief", "manage": true}))
        .unwrap();
    desk.start("a", &["--harness", "claude"]);
    desk.start("chief", &["--seat", "chief"]);
    let harness = if cfg!(feature = "pi") { "pi" } else { "claude" };
    desk.ask(
        "chief",
        &format!("run $ATM start p --harness {harness} ; say ok"),
    );
    assert_eq!(desk.agent("p").lead.as_deref(), Some("chief"));
    assert!(desk.agent("a").lead.is_none());
    fs::write(
        desk.sb.dir.path().join("personal.toml"),
        "harness = 'claude'\n[sandbox]\npersonal = true\n",
    )
    .unwrap();
    desk.start("personal", &["-f", "personal.toml"]);
    desk.ask("a", "say one");

    // An ordinary agent: peers stripped, and no trace, interrupt or seen.
    until("chief's context", || {
        desk.agent("chief").context_tokens.is_some()
    });
    let worker = desk.ask(
        "a",
        "run $ATM list --json ; run $ATM trace chief 2>&1 ; run $ATM interrupt chief 2>&1 ; run $ATM seen chief m1 2>&1 ; say ok",
    );
    assert_eq!(worker.body, "ok");
    let log = desk.log();
    let peer: AgentStatus = log
        .lines()
        // A command's first output line follows `-> 0: `; the rest have lines of their own.
        .map(|line| line.rsplit("-> 0: ").next().unwrap_or(line))
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|a: &AgentStatus| a.id == "chief")
        .expect("chief in a's list");
    assert_eq!((peer.dir, peer.hold, peer.unseen), (None, None, 0));
    assert_eq!(
        (peer.context, peer.context_tokens, peer.context_window),
        (None, None, None)
    );
    for refusal in [
        "atm: only a person or a manage agent can read another agent's trace",
        "atm: only a person or a manage agent can interrupt an agent",
        "atm: only a person keeps a place in a conversation",
    ] {
        assert!(log.contains(refusal), "{refusal}\n{log}");
    }

    // A manager still sees full status of every agent but controls only seats below it and agents it
    // started. Traces remain bounded by what a manager may read: its own login, seat, and grants.
    desk.sb
        .call(
            "seat.new",
            json!({"name": "sub", "lead": "chief", "harness": "claude", "dir": desk.sb.dir.path()}),
        )
        .unwrap();
    desk.sb
        .call("start", json!({"seat": "sub", "dir": desk.sb.dir.path()}))
        .unwrap();
    let chief = desk.ask(
        "chief",
        "run $ATM list --json ; run $ATM trace a ; run $ATM trace a --follow 2>&1 ; run $ATM trace sub 2>&1 ; run $ATM trace p 2>&1 ; run $ATM interrupt sub 2>&1 ; run $ATM interrupt p 2>&1 ; run $ATM interrupt personal 2>&1 ; run $ATM interrupt chief 2>&1 ; run $ATM interrupt a 2>&1 ; run $ATM stop sub 2>&1 ; run $ATM stop p 2>&1 ; run $ATM stop personal 2>&1 ; say ok",
    );
    assert_eq!(chief.body, "ok");
    let log = desk.log();
    for id in ["a", "p", "sub", "personal"] {
        let in_full = log
            .lines()
            .map(|line| line.rsplit("-> 0: ").next().unwrap_or(line))
            .filter_map(|line| serde_json::from_str::<AgentStatus>(line).ok())
            .any(|agent| agent.id == id && agent.dir.is_some());
        assert!(in_full, "the manager's status of {id}\n{log}");
    }
    assert!(log.contains("$ATM trace a -> 0: turn 2  "), "{log}");
    for stopped in ["sub", "p"] {
        let line = format!("$ATM stop {stopped} 2>&1 -> 0: {stopped} stopped");
        assert!(log.contains(&line), "{line}\n{log}");
    }
    for refusal in [
        "atm: a manage agent reads a trace without following it: it would fill your own context",
        "atm: you cannot read sub's trace: it sits in seat sub, whose own files and MCPs a trace can show",
        #[cfg(feature = "pi")]
        "atm: you cannot read p's trace: it signs in with another harness login than yours, whose files a trace can show",
        "atm: sub is idle: no turn to interrupt",
        "atm: p is idle: no turn to interrupt",
        "atm: you cannot interrupt your own turn",
        "$ATM interrupt personal 2>&1 -> 1: atm: personal has no seat and was not started by an agent",
        "$ATM interrupt a 2>&1 -> 1: atm: a has no seat and was not started by an agent",
        "$ATM stop personal 2>&1 -> 1: atm: personal has no seat and was not started by an agent",
    ] {
        assert!(log.contains(refusal), "{refusal}\n{log}");
    }
}

#[test]
fn seat_control_distinguishes_ancestors_siblings_self_people_and_old_records() {
    let desk = Desk::new(&[]);
    for (id, lead) in [
        ("root", None),
        ("lead", Some("root")),
        ("leaf", Some("lead")),
        ("peer", Some("root")),
    ] {
        desk.sb
            .call(
                "seat.new",
                json!({"name": id, "lead": lead, "manage": true}),
            )
            .unwrap();
        desk.start(id, &["--seat", id]);
    }
    let registry = atmd::registry::Registry::new(desk.sb.paths.clone());
    let mark_legacy = |id| {
        let mut record = registry.get(&support::agent_id(id)).unwrap().unwrap();
        assert_eq!(
            record.started_by.take(),
            Some(atm_core::registry::Starter::Person)
        );
        registry.put(&record).unwrap();
    };
    mark_legacy("root");
    mark_legacy("leaf");
    let dir = desk.sb.dir.path().display();
    desk.ask(
        "lead",
        &format!(
            "run $ATM start throwaway --dir {dir} ; run $ATM start kept --dir {dir} ; say ready"
        ),
    );
    let record_path = desk.sb.paths.record(&support::agent_id("throwaway"));
    let record: atm_core::registry::Record =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    assert_eq!(
        record.started_by,
        Some(atm_core::registry::Starter::Agent {
            id: support::agent_id("lead"),
            seat: Some("lead".parse().unwrap()),
        })
    );

    desk.ask("lead", "run $ATM stop root 2>&1 ; run $ATM stop peer 2>&1 ; run $ATM interrupt root 2>&1 ; run $ATM interrupt peer 2>&1 ; say checked");
    desk.ask(
        "peer",
        "run $ATM stop throwaway 2>&1 ; run $ATM stop leaf 2>&1 ; say checked",
    );
    let log = desk.log();
    for (verb, target) in [
        ("stop", "root"),
        ("stop", "peer"),
        ("interrupt", "root"),
        ("interrupt", "peer"),
        ("stop", "throwaway"),
        ("stop", "leaf"),
    ] {
        let line = format!("$ATM {verb} {target} 2>&1 -> 1: atm: {target} is not below you");
        assert!(log.contains(&line), "{line}\n{log}");
    }
    let lead = support::agent_id("lead");
    let first_run = registry.get(&lead).unwrap().unwrap().launcher;
    desk.sb.call("stop", json!({"id": "lead"})).unwrap();
    desk.ask("root", "run $ATM stop leaf ; say done");
    assert!(!desk.sb.paths.record(&support::agent_id("leaf")).exists());
    // A starter going away does not break ancestry while its seat still exists.
    desk.ask("root", "run $ATM stop throwaway ; say done");
    assert!(!record_path.exists());

    // The recorded starter seat retains control in a fresh generation of its own.
    desk.start("lead", &["--seat", "lead"]);
    assert_ne!(registry.get(&lead).unwrap().unwrap().launcher, first_run);
    desk.ask(
        "lead",
        "run $ATM interrupt kept 2>&1 ; run $ATM stop kept ; say done",
    );
    assert!(desk
        .log()
        .contains("interrupt kept 2>&1 -> 1: atm: kept is idle: no turn to interrupt"));
    assert!(registry.get(&support::agent_id("kept")).unwrap().is_none());

    desk.start("self", &[]);
    desk.post("self", "run $ATM stop self");
    until("self stop without manage", || {
        !desk.sb.paths.record(&support::agent_id("self")).exists()
    });

    desk.start("legacy", &[]);
    mark_legacy("legacy");
    desk.ask("peer", "run $ATM stop legacy ; say done");
    assert!(registry
        .get(&support::agent_id("legacy"))
        .unwrap()
        .is_none());
}

fn step_shape(lines: &[TraceLine]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| match line {
            TraceLine::Step(s) => Some(format!("{} {:?}", s.n, s.kind)),
            _ => None,
        })
        .collect()
}

#[test]
fn steps_show_in_the_trace_and_status_and_survive_a_restart() {
    let harnesses = [
        ("claude", "Read"),
        #[cfg(feature = "pi")]
        ("pi", "read"),
    ];
    for (harness, tool) in harnesses {
        let mut desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        desk.post(
            "a",
            &format!("tool {tool} src/a.rs ; gate steps ; say done"),
        );
        desk.entered("steps");
        desk.wait_for_checkpoint("a");
        let label = format!("{tool} src/a.rs");
        let tool_in_status = |desk: &Desk| matches!(&desk.agent("a").work, Work::Working { step: Some(s), .. } if *s == label);
        assert!(tool_in_status(&desk), "{harness}: the tool call in status");
        let lines = desk.trace(json!({"id": "a"}));
        assert_eq!(
            step_shape(&lines),
            [
                format!("1 ToolCall {{ tool: {tool:?}, label: \"src/a.rs\" }}"),
                format!(
                    "2 ToolResult {{ call: Some(1), ok: true, size: {} }}",
                    format!("{tool} src/a.rs: result 1").len()
                ),
            ],
            "{harness}"
        );
        let body = desk
            .sb
            .call("trace.step", json!({"id": "a", "step": 2}))
            .unwrap();
        assert_eq!(
            body,
            json!({"step": 2, "body": format!("{tool} src/a.rs: result 1"), "truncated": false})
        );
        let none = desk.refusal("trace.step", json!({"id": "a", "step": 1}));
        assert_eq!(none.0, code::NOT_FOUND, "a call has no body");

        desk.restart();
        until("the rebuilt trace to show the tool", || {
            tool_in_status(&desk)
        });
        assert_eq!(desk.trace(json!({"id": "a"})), lines, "{harness}: rebuilt");
        desk.release("steps");
        until("the turn to end", || desk.agent("a").work == Work::Idle);
        assert_eq!(desk.agent("a").work, Work::Idle);
    }
}

#[test]
fn an_interrupt_ends_the_turn_tells_its_sender_and_the_interrupter_speaks_next() {
    for (harness, bash) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        let me = person();
        desk.start("a", &["--harness", harness]);
        desk.start("b", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let body = format!("slow 8000 {bash} sleep 8 ; say never");
        let params = json!({"to": "a", "body": body, "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's tool", || {
            matches!(desk.agent("a").work, Work::Working { step: Some(_), .. })
        });
        // b's message waits for a's turn to end.
        desk.ask("b", "run $ATM send a 'say from b' ; say sent");
        assert!(desk.agent("a").interrupt, "{harness}");

        let started = Instant::now();
        let interrupted = desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        assert_eq!(interrupted["turn"], 1);
        let until_ms = interrupted["held_until"].as_u64().expect("a person's hold");
        assert!(until_ms > now_ms() + 100_000);
        assert!(started.elapsed() < Duration::from_secs(5));

        // The command waiting on the turn's message returns with who interrupted it.
        let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
        assert_eq!(
            answer["reply"]["body"],
            format!("a's turn was interrupted by {me}")
        );
        let lines = desk.trace(json!({"id": "a"}));
        let Some(TraceLine::Ended(ended)) = lines.iter().rev().nth(1) else {
            panic!("{lines:?}")
        };
        assert_eq!(ended.how, Ended::Interrupted { by: me.clone() });
        // The running tool was stopped: its call fails.
        assert_eq!(
            step_shape(&lines),
            [
                format!("1 ToolCall {{ tool: {bash:?}, label: \"sleep 8\" }}"),
                format!(
                    "2 ToolResult {{ call: Some(1), ok: false, size: {} }}",
                    if harness == "pi" { 15 } else { 52 }
                ),
            ],
            "{harness}"
        );

        // b's message is held for the interrupter.
        thread::sleep(Duration::from_millis(500));
        let a = desk.agent("a");
        assert_eq!(a.work, Work::Idle, "{harness}");
        assert_eq!(a.hold.map(|h| h.by), Some(me.clone()));
        assert!(!desk.log().contains("got: [m"), "nothing new yet");

        // The interrupter's message starts the next turn, with its context kept; then b's is delivered.
        assert_eq!(desk.ask("a", "say mine").body, "mine");
        assert_eq!(desk.agent("a").hold, None);
        until("b's message", || {
            desk.sb
                .logged("got")
                .iter()
                .any(|got| got.contains("from b"))
        });
        let got = desk.sb.logged("got");
        let mine = got
            .iter()
            .position(|g| g.contains(&format!("from {me}")) && !g.contains("You are"))
            .unwrap();
        let from_b = got.iter().position(|g| g.contains("from b")).unwrap();
        assert!(mine < from_b, "{got:?}");
    }
}

#[test]
fn claude_reports_context_tokens_in_status_list_and_me() {
    let desk = Desk::new(&[("FAKE_CLAUDE_CONTEXT", "1")]);
    desk.sb
        .call("seat.new", json!({"name": "a", "harness": "claude"}))
        .unwrap();
    desk.start("a", &["--seat", "a"]);
    assert_eq!(desk.context("a"), (None, None, None));
    assert_eq!(desk.ask("a", "say one").body, "one");
    until("Claude's context", || {
        desk.context("a") == (Some(15), Some(151_500), Some(1_000_000))
    });

    let out = desk.sb.atm(&["list"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"a  idle  152k\n");
    assert_eq!(desk.ask("a", "run $ATM me ; say ok").body, "ok");
    assert!(desk
        .log()
        .lines()
        .any(|line| line == "context: 152k of 1M (15%)"));
}

#[cfg(feature = "pi")]
#[test]
fn pi_is_asked_its_context_once_a_turn_ends_and_never_ahead_of_a_message() {
    let mut desk = Desk::new(&[]);
    desk.start("a", &["--harness", "pi"]);
    assert_eq!(desk.context("a"), (None, None, None));
    assert_eq!(desk.ask("a", "say one").body, "one");
    // The fake's context grows 1500 of 10000 tokens a turn.
    until("the context after turn 1", || {
        desk.context("a") == (Some(15), Some(1_500), Some(10_000))
    });

    // A message that waits for turn 2 to end is delivered before anything is asked.
    desk.post("a", "work 1000 ; say two");
    until("turn 2", || desk.agent("a").work != Work::Idle);
    desk.post("a", "say three");
    let context = (Some(45), Some(4_500), Some(10_000));
    until("the context after turn 3", || desk.context("a") == context);
    assert_eq!(
        desk.sb.logged("in"),
        [
            "prompt idle",
            "get_session_stats idle",
            "prompt idle",
            "prompt idle",
            "get_session_stats idle",
        ]
    );

    desk.restart();
    assert_eq!(desk.context("a"), context, "read again from the output");
    assert_eq!(desk.ask("a", "run $ATM me ; say ok").body, "ok");
    assert!(desk
        .log()
        .contains("$ATM me -> 0: a (ephemeral)\ncontext: 5k of 10k (45%)"));
}

#[test]
fn what_the_harness_holds_at_an_interrupt_waits_for_the_interrupter() {
    for (harness, bash) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        let me = person();
        desk.start("a", &["--harness", harness]);
        desk.start("b", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let body = format!("slow 8000 {bash} sleep 8 ; say never");
        let params = json!({"to": "a", "body": body, "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's tool", || {
            matches!(desk.agent("a").work, Work::Working { step: Some(_), .. })
        });
        // Mine and another agent's blocker, both slipped in: the harness has them and takes neither while the
        // tool runs.
        let params = json!({"to": "a", "body": "say my earlier one", "blocker": true});
        let earlier = desk.sb.call("send", params).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        desk.ask(
            "b",
            "run $ATM send a --blocker --no-wait 'say from b' ; say sent",
        );
        let queued = |log: &str| {
            log.matches("in: user busy").count() + log.matches("in: prompt busy").count()
        };
        until("both slips in a's harness", || queued(&desk.log()) == 2);

        desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        waiting.next(Some(WAIT)).unwrap().unwrap();
        thread::sleep(Duration::from_millis(500));
        let a = desk.agent("a");
        assert_eq!(a.work, Work::Idle, "{harness}: neither ran");
        assert_eq!(a.hold.map(|h| h.by), Some(me.clone()), "{harness}");
        // Held, and not yet seen; b's is not mine to see.
        assert_eq!(a.untaken, [earlier.as_str()], "{harness}");
        let got = |text: &str| desk.sb.logged("script").iter().any(|g| g == text);
        assert!(
            !got("say my earlier one") && !got("say from b"),
            "{harness}"
        );

        // My next message goes first; then both are delivered.
        assert_eq!(desk.ask("a", "say mine").body, "mine", "{harness}");
        until("both delivered", || {
            got("say my earlier one") && got("say from b")
        });
        let order = desk.sb.logged("script");
        let at = |text: &str| order.iter().position(|g| g == text).unwrap();
        assert!(
            at("say mine") < at("say my earlier one"),
            "{harness}: {order:?}"
        );
        assert!(at("say mine") < at("say from b"), "{harness}: {order:?}");
    }
}

#[test]
fn a_hold_is_not_shown_while_a_turn_runs() {
    let desk = Desk::new(&[]);
    let me = person();
    desk.start("a", &["--harness", "claude"]);
    // Let the interrupt establish the hold before the fake starts its own turn.
    let id = desk.post("a", "later background ; gate first ; say never");
    desk.entered("first");
    until(
        "the first turn",
        || matches!(desk.agent("a").work, Work::Working { message: Some(m), .. } if m == id),
    );
    desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
    until("the hold", || desk.agent("a").hold.is_some());
    desk.release("background");
    desk.entered("background-turn");
    desk.wait_for_checkpoint("a");
    let working = desk.agent("a");
    assert!(matches!(working.work, Work::Working { message: None, .. }));
    assert_eq!(working.hold, None, "a hold is hidden while it works");
    desk.release("background-turn");
    until("the hold after the background turn", || {
        let a = desk.agent("a");
        a.work == Work::Idle && a.hold.is_some()
    });
    assert_eq!(
        desk.agent("a").hold.map(|h| h.by),
        Some(me),
        "still his to speak next"
    );
}

#[test]
fn my_messages_an_agent_has_not_taken_are_listed_until_it_takes_them() {
    for (harness, bash) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        desk.start("b", &["--harness", harness]);
        desk.post("a", &format!("slow 3000 {bash} sleep 3 ; say one"));
        until("a's tool", || {
            matches!(desk.agent("a").work, Work::Working { step: Some(_), .. })
        });
        // A blocker goes to the harness, which takes it only at the turn's end; a plain message waits in atmd.
        let params = json!({"to": "a", "body": "say two", "blocker": true});
        let two = desk.sb.call("send", params).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let three = desk.post("a", "say three");
        // b's message to a is not mine.
        desk.ask("b", "run $ATM send a 'say from b' ; say sent");
        until("the blocker in a's harness", || {
            desk.log().matches("in: user busy").count()
                + desk.log().matches("in: prompt busy").count()
                >= 1
        });
        assert_eq!(
            desk.agent("a").untaken,
            [two.clone(), three.clone()],
            "{harness}"
        );
        assert!(desk.agent("b").untaken.is_empty());
        until("all taken", || desk.agent("a").untaken.is_empty());
        assert!(
            desk.sb.logged("script").iter().any(|s| s == "say two"),
            "{harness}: listed until taken"
        );
    }
}

#[cfg(feature = "pi")]
#[test]
fn pi_is_asked_its_context_only_once_it_has_settled() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "pi"]);
    // turn_end, then agent_end and agent_settled half a second later.
    assert_eq!(desk.ask("a", "settle 500 ; say one").body, "one");
    until("the context", || desk.agent("a").context == Some(15));
    assert_eq!(
        desk.sb.logged("in"),
        ["prompt idle", "get_session_stats idle"]
    );
}

#[test]
fn a_turn_the_harness_begins_itself_is_shown_and_can_be_interrupted() {
    let desk = Desk::new(&[]);
    let me = person();
    desk.start("a", &["--harness", "claude"]);
    // After this turn, claude starts one of its own, as when a background task it ran ends.
    assert_eq!(desk.ask("a", "later 300 ; say ok").body, "ok");
    until("the unprompted turn's tool", || {
        matches!(desk.agent("a").work, Work::Working { step: Some(_), .. })
    });
    let Work::Working {
        message,
        from,
        step,
        ..
    } = desk.agent("a").work
    else {
        unreachable!()
    };
    assert_eq!((message, from), (None, None), "no message began it");
    assert_eq!(step.as_deref(), Some("Bash background-task"));
    let lines = desk.trace(json!({"id": "a"}));
    assert!(
        matches!(
            lines.get(1),
            Some(TraceLine::Turn(atm_protocol::TurnStart {
                turn: 2,
                message: None,
                from: None,
                ..
            }))
        ),
        "{lines:?}"
    );
    assert_eq!(
        step_shape(&lines),
        ["1 ToolCall { tool: \"Bash\", label: \"background-task\" }"]
    );

    let interrupted = desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
    assert_eq!(interrupted["turn"], 2);
    until("the end", || desk.agent("a").work == Work::Idle);
    let lines = desk.trace(json!({"id": "a"}));
    let Some(TraceLine::Ended(ended)) = lines.iter().rev().nth(1) else {
        panic!("{lines:?}")
    };
    assert_eq!(ended.how, Ended::Interrupted { by: me });
    // Nobody started it: nobody is told it ended.
    assert!(!desk.log().contains("was interrupted by"), "{}", desk.log());
}

#[test]
fn a_message_sent_while_the_harness_runs_a_turn_of_its_own_gets_a_turn_of_its_own() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    desk.post("a", "later 500 ; say first");
    until(
        "claude's own turn",
        || matches!(&desk.agent("a").work, Work::Working { step: Some(s), .. } if s.contains("background-task")),
    );
    // Plain, so it waits for the turn to end, as for any turn; written at once, claude would take it into its own
    // turn and its answer would be the background turn's.
    assert_eq!(desk.ask("a", "say second").body, "second");
    let starts: Vec<Option<String>> = desk
        .trace(json!({"id": "a", "turns": 5}))
        .into_iter()
        .filter_map(|line| match line {
            TraceLine::Turn(turn) => Some(turn.message),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 3, "{starts:?}");
    assert_eq!(starts[1], None, "claude's own");
    assert!(starts[2].is_some(), "{starts:?}");
}

#[test]
fn an_interrupt_that_comes_too_late_says_so() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    let socket = desk.sb.paths.socket();
    // a reads the interrupt only once its turn has ended well: the interrupt finds it idle.
    let params = json!({"to": "a", "body": "lagging ; think 1500 ; say done", "wait": true});
    let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
    waiting.next(Some(WAIT)).unwrap();
    until("a's turn", || {
        matches!(desk.agent("a").work, Work::Working { .. })
    });
    let error = desk.sb.call("interrupt", json!({"id": "a"})).unwrap_err();
    assert_eq!(
        error.to_string(),
        "a's turn 1 ended on its own (answered) before the interrupt reached it; what waits for it is held for you all the same"
    );
    // Its sender has the answer; the interrupter still speaks next.
    let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(answer["reply"]["body"], "done");
    assert_eq!(desk.agent("a").hold.map(|h| h.by), Some(person()));
    let lines = desk.trace(json!({"id": "a"}));
    let Some(TraceLine::Ended(ended)) = lines.iter().rev().nth(1) else {
        panic!("{lines:?}")
    };
    assert_eq!(ended.how, Ended::Answered);
}

/// The turns of a's trace that have ended, and how.
fn ends(desk: &Desk) -> Vec<(u64, Ended)> {
    desk.trace(json!({"id": "a", "turns": 3}))
        .into_iter()
        .filter_map(|line| match line {
            TraceLine::Ended(end) => Some((end.turn, end.how)),
            _ => None,
        })
        .collect()
}

const HARNESS_BASH: [(&str, &str); 1 + cfg!(feature = "pi") as usize] = [
    ("claude", "Bash"),
    #[cfg(feature = "pi")]
    ("pi", "bash"),
];

#[test]
fn a_slip_the_harness_starts_before_it_reads_the_interrupt_is_ended_and_held() {
    for (harness, _) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        let me = person();
        desk.start("a", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        // a reads the interrupt only once it has begun its next turn: the slip it holds.
        let params = json!({"to": "a", "body": "lagging ; think 3000 ; say first", "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's turn", || {
            matches!(desk.agent("a").work, Work::Working { .. })
        });
        let params = json!({"to": "a", "body": "work 3000 ; say slip", "blocker": true});
        desk.sb.call("send", params).unwrap();
        let queued = |log: &str| {
            log.matches("in: user busy").count() + log.matches("in: prompt busy").count()
        };
        until("the slip in a's harness", || queued(&desk.log()) == 1);

        // Answered once the harness reads it, in the slip's turn: that is the turn it ended.
        let interrupted = desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        assert_eq!(interrupted["turn"], 2, "{harness}");
        let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
        assert_eq!(
            answer["reply"]["body"], "first",
            "{harness}: turn 1 ended well"
        );
        until("a idle", || desk.agent("a").work == Work::Idle);
        assert_eq!(
            ends(&desk),
            [
                (1, Ended::Answered),
                (2, Ended::Interrupted { by: me.clone() })
            ],
            "{harness}"
        );
        until("the hold", || desk.agent("a").hold.is_some());
        assert_eq!(desk.agent("a").hold.map(|h| h.by), Some(me.clone()));

        // The slip waits again: my next message goes first.
        assert_eq!(desk.ask("a", "say mine").body, "mine", "{harness}");
        let slip = "work 3000 ; say slip";
        until("the slip again", || {
            desk.sb
                .logged("script")
                .iter()
                .filter(|s| *s == slip)
                .count()
                == 2
        });
        let order = desk.sb.logged("script");
        let mine = order.iter().position(|s| s == "say mine").unwrap();
        let again = order.iter().rposition(|s| s == slip).unwrap();
        assert!(mine < again, "{harness}: {order:?}");
    }
}

#[test]
fn an_interrupt_the_harness_never_answers_gives_up_and_delivery_goes_on() {
    for (harness, _) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let params = json!({"to": "a", "body": "mute ; work 12000 ; say done", "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's turn", || {
            matches!(desk.agent("a").work, Work::Working { .. })
        });
        let error = desk.sb.call("interrupt", json!({"id": "a"})).unwrap_err();
        assert_eq!(
            error.to_string(),
            "a was asked to end its turn, and has not ended it after 10s; what waits for it stays held for you",
            "{harness}"
        );
        // Asked again while the turn runs, a fresh line goes out, which this harness answers.
        let interrupted = desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        assert_eq!(interrupted["turn"], 1, "{harness}");
        let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
        assert_eq!(
            answer["reply"]["body"],
            format!("a's turn was interrupted by {}", person()),
            "{harness}"
        );
        // And delivery goes on.
        assert_eq!(desk.ask("a", "say next").body, "next", "{harness}");
    }
}

#[test]
fn what_the_harness_would_not_drop_at_an_interrupt_is_not_promised_to_the_hold() {
    for (harness, _) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let params = json!({"to": "a", "body": "keep ; gate first ; say never", "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        desk.entered("first");
        let slip = "gate slip ; say slip";
        let sent = desk
            .sb
            .call("send", json!({"to": "a", "body": slip, "blocker": true}))
            .unwrap();
        let queued = |log: &str| {
            log.matches("in: user busy").count() + log.matches("in: prompt busy").count()
        };
        until("the slip in a's harness", || queued(&desk.log()) == 1);

        let interrupted = desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        assert_eq!(interrupted["kept"], 1, "{harness}: {interrupted}");
        waiting.next(Some(WAIT)).unwrap().unwrap();
        // See the slip running before waiting for idle, which could also mean the gap before it starts.
        desk.entered("slip");
        desk.wait_for_checkpoint("a");
        assert!(
            matches!(desk.agent("a").work, Work::Working { message: Some(m), .. }
            if Some(m.as_str()) == sent["id"].as_str())
        );
        desk.release("slip");
        until("the hold after the kept slip", || {
            let a = desk.agent("a");
            a.work == Work::Idle && a.hold.is_some()
        });
        let hold = desk.agent("a").hold.expect("a person's hold");
        assert_eq!(hold.kept, 0, "{harness}");
        // The slip it kept ran before my next message, as the answer said.
        assert_eq!(desk.ask("a", "say mine").body, "mine", "{harness}");
        let order = desk.sb.logged("script");
        let slip = order.iter().position(|s| s == slip).unwrap();
        let mine = order.iter().position(|s| s == "say mine").unwrap();
        assert!(slip < mine, "{harness}: {order:?}");
    }
}

#[test]
fn a_slip_dropped_at_an_interrupt_whose_word_of_it_is_lost_waits_again() {
    for (harness, _) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let params = json!({"to": "a", "body": "drop ; work 5000 ; say never", "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's turn", || {
            matches!(desk.agent("a").work, Work::Working { .. })
        });
        // A slip the harness has said it holds.
        desk.sb
            .call(
                "send",
                json!({"to": "a", "body": "say slip", "blocker": true}),
            )
            .unwrap();
        let queued = |log: &str| {
            log.matches("in: user busy").count() + log.matches("in: prompt busy").count()
        };
        until("the slip in a's harness", || queued(&desk.log()) == 1);
        desk.sb.call("interrupt", json!({"id": "a"})).unwrap();
        waiting.next(Some(WAIT)).unwrap().unwrap();

        // The harness dropped the slip and never said so: once that is plain, my next message goes, then the
        // slip again.
        let params = json!({"to": "a", "body": "say mine", "wait": true});
        let mut mine = client::open(&socket, "send", params, WAIT).unwrap();
        mine.next(Some(WAIT)).unwrap();
        let answer = mine.next(Some(Duration::from_secs(30))).unwrap().unwrap();
        assert_eq!(answer["reply"]["body"], "mine", "{harness}");
        until("the slip again", || {
            desk.sb.logged("script").iter().any(|s| s == "say slip")
        });
        let order = desk.sb.logged("script");
        let first = order.iter().position(|s| s == "say mine");
        let slip = order.iter().position(|s| s == "say slip");
        assert!(first < slip, "{harness}: {order:?}");
    }
}

#[test]
fn an_interrupt_the_harness_refuses_says_why_and_holds_nothing() {
    for (harness, _) in HARNESS_BASH {
        let desk = Desk::new(&[]);
        desk.start("a", &["--harness", harness]);
        let socket = desk.sb.paths.socket();
        let params = json!({"to": "a", "body": "refuse ; work 2000 ; say done", "wait": true});
        let mut waiting = client::open(&socket, "send", params, WAIT).unwrap();
        waiting.next(Some(WAIT)).unwrap();
        until("a's turn", || {
            matches!(desk.agent("a").work, Work::Working { .. })
        });
        let error = desk.sb.call("interrupt", json!({"id": "a"})).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("{harness} would not end a's turn 1: refused by the fake")
        );
        assert_eq!(desk.agent("a").hold, None, "{harness}");
        let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
        assert_eq!(answer["reply"]["body"], "done", "{harness}");
    }
}

#[test]
fn a_trace_names_its_run_and_a_request_for_an_ended_run_is_refused() {
    let desk = Desk::new(&[]);
    desk.start("a", &["--harness", "claude"]);
    desk.ask("a", "tool Read src/a.rs ; say done");
    let lines = desk.trace(json!({"id": "a"}));
    let Some(TraceLine::Run(run)) = lines.first().cloned() else {
        panic!("{lines:?}")
    };
    let body = desk
        .sb
        .call("trace.step", json!({"id": "a", "step": 2, "run": run}))
        .unwrap();
    assert_eq!(body["body"], "Read src/a.rs: result 1");

    // Stopped and started again: a new run, which numbers its steps anew.
    let stopped = desk.sb.atm(&["stop", "a"]);
    assert!(stopped.status.success());
    desk.start("a", &["--harness", "claude"]);
    desk.ask("a", "tool Read src/b.rs ; say done");
    let ended = (
        "not_found".to_owned(),
        "a's run you are reading has ended".to_owned(),
    );
    let step = json!({"id": "a", "step": 2, "run": run});
    assert_eq!(desk.refusal("trace.step", step), ended);
    let earlier = json!({"id": "a", "before": 2, "run": run});
    assert_eq!(desk.refusal("trace", earlier), ended);
    // Naming no run reads the current one.
    let body = desk
        .sb
        .call("trace.step", json!({"id": "a", "step": 2}))
        .unwrap();
    assert_eq!(body["body"], "Read src/b.rs: result 1");
    let lines = desk.trace(json!({"id": "a"}));
    assert!(
        matches!(lines.first(), Some(TraceLine::Run(new)) if *new != run),
        "{lines:?}"
    );
}
