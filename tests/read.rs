//! History and list over the daemon socket, with the real store and kernel-stamped callers.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::{self, CallError, Lines};
use atm_core::limits::{MAX_IMAGE, MAX_LINE};
use atm_core::message::{Draft, Message};
use atm_protocol::{code, HistoryImageLine, HistoryLine};
use atmd::store::Store;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use support::Sandbox;

const SECOND: Duration = Duration::from_secs(1);

fn person() -> String {
    let output = Command::new("id").arg("-un").output().unwrap();
    assert!(output.status.success());
    format!("@{}", String::from_utf8(output.stdout).unwrap().trim())
}

fn seed(sb: &Sandbox, messages: &[(&str, &str, &str)]) {
    let store = Store::open(&sb.paths.root).unwrap();
    for &(from, to, body) in messages {
        store
            .append(Draft {
                firing: None,
                sent_at: None,
                from: from.parse().unwrap(),
                to: to.parse().unwrap(),
                body: body.into(),
                reply_to: None,
                blocker: false,
                fyi: false,
                notice: false,
                final_text: false,
            })
            .unwrap();
    }
}

fn start(sb: &Sandbox, id: &str, harness: &str) {
    sb.call(
        "start",
        json!({"id": id, "harness": harness, "dir": sb.dir.path()}),
    )
    .unwrap();
}

fn history(sb: &Sandbox, params: Value) -> Lines {
    client::open(&sb.paths.socket(), "history", params, SECOND).unwrap()
}

fn next(lines: &mut Lines) -> HistoryLine {
    serde_json::from_value(lines.next(Some(SECOND)).unwrap().expect("history line")).unwrap()
}

fn next_message(lines: &mut Lines) -> Message {
    match next(lines) {
        HistoryLine::Message(message) => message,
        line => panic!("expected a message, got {line:?}"),
    }
}

fn read_ids(sb: &Sandbox, params: Value) -> Vec<String> {
    let mut lines = history(sb, params);
    let mut ids = Vec::new();
    loop {
        match next(&mut lines) {
            HistoryLine::Message(m) => ids.push(m.id.to_string()),
            HistoryLine::End(true) => break,
            HistoryLine::End(false) => panic!("unexpected false end marker"),
        }
    }
    assert_eq!(lines.next(Some(SECOND)).unwrap(), None);
    ids
}

#[test]
fn a_person_reads_everything_or_one_conversation() {
    let sb = Sandbox::new();
    let me = person();
    seed(
        &sb,
        &[
            (&me, "a", "question"),
            ("a", "b", "side conversation"),
            ("a", &me, "answer"),
            (&me, "b", "another conversation"),
        ],
    );
    let _daemon = sb.atmd(&[]);

    assert_eq!(read_ids(&sb, json!({})), ["m1", "m2", "m3", "m4"]);
    assert_eq!(read_ids(&sb, json!({"with": ["a"]})), ["m1", "m3"]);
}

#[test]
fn a_person_reads_two_agents_conversation() {
    let sb = Sandbox::new();
    seed(
        &sb,
        &[
            ("b", "a", "question"),
            ("a", "c", "other conversation"),
            ("a", "b", "answer"),
        ],
    );
    let _daemon = sb.atmd(&[]);

    assert_eq!(read_ids(&sb, json!({"with": ["a", "b"]})), ["m1", "m3"]);
}

fn send_picture(sb: &Sandbox, bytes: &[u8], as_: Option<&str>) -> Value {
    let source = sb.dir.path().join("picture.png");
    fs::write(&source, bytes).unwrap();
    let sent = sb
        .call(
            "send",
            json!({"as": as_, "to": "reader", "body": "Look at [Image #7]", "images": [
                {"number": 7, "path": source},
            ]}),
        )
        .unwrap();
    fs::remove_file(source).unwrap();
    sent["id"].clone()
}

#[test]
fn a_person_reads_a_full_size_picture_from_another_conversation() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    start(&sb, "reader", "claude");
    let added = sb.atm(&["person", "add", "relay-fixture", "--reach", "reader"]);
    assert!(added.status.success(), "{added:?}");
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    // The send path identifies the image by signature. A repeating pattern of a different period
    // from the chunk size makes this sensitive to missing, doubled or out-of-order chunks.
    bytes.extend((0..251u8).cycle().take(MAX_IMAGE as usize - bytes.len()));
    let id = send_picture(&sb, &bytes, Some("@relay-fixture"));
    let message = next_message(&mut history(
        &sb,
        json!({"with": ["@relay-fixture", "reader"]}),
    ));
    assert_eq!(message.id.to_string(), id.as_str().unwrap());
    assert!(!message.involves(&person().parse().unwrap()));

    let mut stream = client::open(
        &sb.paths.socket(),
        "history.image",
        json!({"id": id, "number": 7}),
        SECOND,
    )
    .unwrap();
    let wait = Some(Duration::from_secs(5));
    assert_eq!(
        stream.next(wait).unwrap(),
        Some(json!({"image": {"media_type": "image/png", "bytes": MAX_IMAGE}}))
    );
    let mut got = Vec::new();
    let mut chunks = 0;
    while let Some(line) = stream.next(wait).unwrap() {
        let HistoryImageLine::Chunk(chunk) = serde_json::from_value(line).unwrap() else {
            panic!("expected a chunk");
        };
        assert!(chunk.len() < MAX_LINE);
        got.extend(STANDARD.decode(chunk).unwrap());
        chunks += 1;
    }
    assert!(chunks > 1);
    assert!(got == bytes, "picture changed in transit");

    assert!(matches!(
        sb.call("history.image", json!({"id": id, "number": 8})),
        Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND && e.message.ends_with("has no picture #8")
    ));
    for (params, code) in [
        (json!({"id": "m9999", "number": 7}), code::NOT_FOUND),
        (json!({"id": id, "number": 0}), code::INVALID_PARAMS),
        (
            json!({"id": "../picture.png", "number": 7}),
            code::INVALID_PARAMS,
        ),
    ] {
        assert!(
            matches!(sb.call("history.image", params), Err(CallError::Daemon(e)) if e.code == code)
        );
    }

    let archived = sb
        .paths
        .message_images()
        .join(format!("{}-7.png", message.id));
    OpenOptions::new()
        .append(true)
        .open(&archived)
        .unwrap()
        .write_all(&[0])
        .unwrap();
    let params = json!({"id": id, "number": 7});
    assert!(matches!(
        sb.call("history.image", params.clone()),
        Err(CallError::Daemon(e)) if e.code == code::INTERNAL
    ));
    fs::remove_file(archived).unwrap();
    assert!(matches!(
        sb.call("history.image", params),
        Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND && e.message == "stored picture is missing"
    ));
}

#[test]
fn no_agent_reads_picture_bytes_even_if_it_may_read_the_message() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    start(&sb, "reader", "claude");
    start(&sb, "observer", "claude");
    let id = send_picture(&sb, b"\x89PNG\r\n\x1a\n", None);
    fs::write(
        sb.dir.path().join("check-picture.py"),
        r#"import json, socket, sys
path, mid, agent = sys.argv[1:]
def call(method, params):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(5)
        conn.connect(path)
        conn.sendall(json.dumps(dict(id='check', method=method, params=params)).encode() + b'\n')
        with conn.makefile() as lines:
            return [json.loads(line) for line in lines]
visible = call('history', {})
assert any(r['result'].get('message', {}).get('id') == mid for r in visible) == (agent == 'reader')
reply = call('history.image', dict(id=mid, number=7))
assert len(reply) == 1 and reply[0]['error']['code'] == 'refused', reply
print('checked')
"#,
    )
    .unwrap();
    for agent in ["reader", "observer"] {
        let command = format!(
            "python3 check-picture.py '{}' {} {agent}",
            sb.paths.socket().display(),
            id.as_str().unwrap()
        );
        let wait = Duration::from_secs(10);
        let mut lines = client::open(
            &sb.paths.socket(),
            "send",
            json!({"to": agent, "body": format!("run {command} ; say done"), "wait": true}),
            wait,
        )
        .unwrap();
        assert!(lines.next(Some(wait)).unwrap().is_some(), "send ack");
        assert!(lines.next(Some(wait)).unwrap().is_some(), "turn answer");
        assert!(sb
            .logged("ran")
            .contains(&format!("{command} -> 0: checked")));
    }
}

#[test]
fn history_rejects_bad_addresses_and_more_than_two() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    for with in [vec!["bad id"], vec!["a", "b", "c"]] {
        let mut lines = history(&sb, json!({"with": with, "follow": true}));
        assert!(matches!(
            lines.next(Some(SECOND)),
            Err(CallError::Daemon(error)) if error.code == code::INVALID_PARAMS
        ));
        assert_eq!(lines.next(Some(SECOND)).unwrap(), None);
    }
}

#[test]
fn an_agent_reads_only_its_own() {
    let sb = Sandbox::scripted();
    let me = person();
    seed(
        &sb,
        &[
            ("a", "b", "alpha asks bravo"),
            ("b", "a", "bravo tells alpha"),
            ("c", "a", "charlie tells alpha"),
            ("b", "c", "private bravo-charlie message"),
            (&me, "b", "private person-bravo message"),
        ],
    );
    let _daemon = sb.atmd(&[]);
    // Launch the fake fixture directly so identity is real but routing is not
    // under test. The daemon does not own this fixture's input pipe.
    let record = support::launch_scripted(&sb, "a", "claude");
    let mut input = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(record.input)
        .unwrap();
    let prompt = json!({
        "type": "user",
        "message": {
            "content": r#"run "$ATM" history ; run "$ATM" history b ; run "$ATM" history b c 2>&1 ; say done"#
        }
    });
    writeln!(input, "{prompt}").unwrap();

    // The fake logs stdout after each command; the refusal's stderr was redirected there too.
    let refusal = r#""$ATM" history b c 2>&1 -> "#;
    let deadline = Instant::now() + Duration::from_secs(5);
    let log = loop {
        let log = fs::read_to_string(&sb.log).unwrap_or_default();
        if log
            .lines()
            .filter_map(|line| line.strip_prefix("ran: "))
            .any(|line| line.starts_with(refusal))
            && log.ends_with('\n')
        {
            break log;
        }
        assert!(Instant::now() < deadline, "fake did not finish: {log}");
        thread::sleep(Duration::from_millis(10));
    };
    let mut commands = log.split("\nran: ").skip(1);
    let all = commands.next().unwrap();
    let with_b = commands.next().unwrap();
    let refused = commands.next().unwrap();
    assert!(all.starts_with(r#""$ATM" history -> 0: "#), "{all}");
    assert!(with_b.starts_with(r#""$ATM" history b -> 0: "#), "{with_b}");
    for output in [all, with_b] {
        assert!(output.contains("alpha asks bravo"), "{output}");
        assert!(output.contains("bravo tells alpha"), "{output}");
        assert!(
            !output.contains("private bravo-charlie message"),
            "{output}"
        );
        assert!(!output.contains("private person-bravo message"), "{output}");
    }
    assert!(all.contains("charlie tells alpha"), "{all}");
    assert!(!with_b.contains("charlie tells alpha"), "{with_b}");
    let refusal_result = refused.strip_prefix(refusal).unwrap();
    assert!(!refusal_result.starts_with("0: "), "{refused}");
    assert!(
        refused.contains("you can only read your own conversations"),
        "{refused}"
    );
}

#[test]
fn last_limits_the_backlog() {
    let sb = Sandbox::new();
    seed(&sb, &[("a", "b", "message"); 55]);
    seed(&sb, &[("b", "c", "more recent, but outside the filter")]);
    let _daemon = sb.atmd(&[]);

    assert_eq!(
        read_ids(&sb, json!({})),
        (7..=56).map(|n| format!("m{n}")).collect::<Vec<_>>()
    );
    assert_eq!(
        read_ids(&sb, json!({"with": ["a", "b"], "last": 2})),
        ["m54", "m55"]
    );
    assert!(read_ids(&sb, json!({"last": 0})).is_empty());
}

#[test]
fn follow_gets_new_messages() {
    let sb = Sandbox::scripted();
    let me = person();
    seed(&sb, &[(&me, "a", "old"), ("a", "b", "other conversation")]);
    let _daemon = sb.atmd(&[]);
    start(&sb, "a", "claude");
    #[cfg(feature = "pi")]
    start(&sb, "b", "pi");
    #[cfg(not(feature = "pi"))]
    start(&sb, "b", "claude");
    let mut lines = history(&sb, json!({"with": ["a"], "follow": true}));
    assert_eq!(next_message(&mut lines).id, "m1".parse().unwrap());

    sb.call("send", json!({"to": "b", "body": "think 5000"}))
        .unwrap();
    let sent = sb
        .call("send", json!({"to": "a", "body": "think 5000"}))
        .unwrap();
    let message = next_message(&mut lines);
    assert_eq!(message.id.to_string(), sent["id"].as_str().unwrap());
    assert_eq!(message.body, "think 5000");
}

#[test]
fn after_reads_everything_since_an_id_and_follows_on() {
    let sb = Sandbox::scripted();
    let me = person();
    // More than a follower's batch and more than one scan of the store, with another conversation in between.
    let mut messages = vec![(me.as_str(), "a", "first")];
    for _ in 0..1100 {
        messages.push(("a", me.as_str(), "more"));
        messages.push(("a", "b", "other conversation"));
    }
    seed(&sb, &messages);
    let _daemon = sb.atmd(&[]);
    start(&sb, "a", "claude");

    let all = read_ids(&sb, json!({"with": ["a"], "after": "m1"}));
    assert_eq!(all.len(), 1100);
    assert_eq!(all.first().map(String::as_str), Some("m2"));
    assert_eq!(all.last().map(String::as_str), Some("m2200"));
    assert_eq!(
        read_ids(&sb, json!({"with": ["a"], "after": "m2198"})),
        ["m2200"]
    );
    assert!(read_ids(&sb, json!({"with": ["a"], "after": "m2201"})).is_empty());

    let mut lines = history(
        &sb,
        json!({"with": ["a"], "after": "m2198", "follow": true}),
    );
    assert_eq!(next_message(&mut lines).id, "m2200".parse().unwrap());
    let sent = sb
        .call("send", json!({"to": "a", "body": "think 5000"}))
        .unwrap();
    assert_eq!(
        next_message(&mut lines).id.to_string(),
        sent["id"].as_str().unwrap()
    );
}

#[test]
fn after_an_id_the_store_does_not_hold_is_refused() {
    let sb = Sandbox::new();
    seed(&sb, &[("a", "b", "only")]);
    let _daemon = sb.atmd(&[]);
    for follow in [false, true] {
        let mut lines = history(&sb, json!({"after": "m2", "follow": follow}));
        assert!(matches!(
            lines.next(Some(SECOND)),
            Err(CallError::Daemon(error))
                if error.code == code::NOT_FOUND && error.message == "no message 'm2'"
        ));
        assert_eq!(lines.next(Some(SECOND)).unwrap(), None);
    }
}

#[test]
fn after_and_last_together_are_refused_by_the_daemon_too() {
    let sb = Sandbox::new();
    seed(&sb, &[("a", "b", "only")]);
    let _daemon = sb.atmd(&[]);
    let mut lines = history(&sb, json!({"after": "m1", "last": 5}));
    assert!(matches!(
        lines.next(Some(SECOND)),
        Err(CallError::Daemon(error))
            if error.code == code::INVALID_PARAMS && error.message == "give --after or --last, not both"
    ));
}

fn wait_for_threads(pid: u32, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let threads: usize = status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        if threads == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected} threads, found {threads}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn follow_stops_when_the_client_leaves() {
    let sb = Sandbox::new();
    seed(&sb, &[("a", "b", "backlog")]);
    let daemon = sb.atmd(&[]);
    let pid = daemon.child.id();
    // The main thread and the scheduler's: the readiness request has finished.
    wait_for_threads(pid, 2);
    for _ in 0..2 {
        let mut lines = history(&sb, json!({"follow": true}));
        assert_eq!(next_message(&mut lines).id, "m1".parse().unwrap());
        wait_for_threads(pid, 3);
        drop(lines);
        wait_for_threads(pid, 2);
    }
}

#[test]
fn list_gives_running_ids_sorted() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    start(&sb, "zebra", "claude");
    start(
        &sb,
        "aardvark",
        if cfg!(feature = "codex") {
            "codex"
        } else {
            "claude"
        },
    );
    start(
        &sb,
        "mouse",
        if cfg!(feature = "pi") { "pi" } else { "claude" },
    );
    sb.call("stop", json!({"id": "mouse"})).unwrap();

    let mut lines = client::open(&sb.paths.socket(), "list", json!({}), SECOND).unwrap();
    assert_eq!(
        lines.next(Some(SECOND)).unwrap(),
        Some(json!({
            "ids": ["aardvark", "zebra"],
            "entries": [
                {"id": "aardvark", "running": true, "seat": false, "summary": ""},
                {"id": "zebra", "running": true, "seat": false, "summary": ""},
            ]
        }))
    );
    assert_eq!(lines.next(Some(SECOND)).unwrap(), None);
}
