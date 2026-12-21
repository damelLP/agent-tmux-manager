//! `atm` against a one-shot fake daemon on a temp `ATM_CORE_HOME`.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_core::message::{Firing, Image, Message};
use atm_core::paths::Paths;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
}

/// A state folder and a working folder (with a `sub` folder) in one temp folder.
fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(work.join("sub")).unwrap();
    Env {
        _tmp: tmp,
        root,
        work,
    }
}

/// Answers one connection on `<root>/run/atmd.sock` with `reply` and returns the request it read.
fn serve_once(root: &Path, reply: Value) -> JoinHandle<Value> {
    serve(root, vec![reply], false)
}

/// Answers one connection on `<root>/run/atmd.sock` with `replies`, one per line, and returns the request it read.
/// With `hold`, the connection stays open until the client leaves, so `atm` must stop on its own.
fn serve(root: &Path, replies: Vec<Value>, hold: bool) -> JoinHandle<Value> {
    let paths = Paths::at(root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        for reply in replies {
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            conn.write_all(&out).unwrap();
        }
        if hold {
            conn.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).expect("atm did not hang up");
        }
        serde_json::from_str(&line).unwrap()
    })
}

/// Answers one connection for each of `replies` in turn, each with its lines, and returns the requests read.
fn serve_each(root: &Path, replies: Vec<Vec<Value>>) -> JoinHandle<Vec<Value>> {
    let paths = Paths::at(root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    std::thread::spawn(move || {
        let mut requests = Vec::new();
        for lines in replies {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            for reply in lines {
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                conn.write_all(&out).unwrap();
            }
            requests.push(serde_json::from_str(&line).unwrap());
        }
        requests
    })
}

/// `atm` with its clock in UTC, for the commands that print times.
fn atm_utc(e: &Env, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_atm"))
        .args(args)
        .current_dir(&e.work)
        .env("ATM_CORE_HOME", &e.root)
        .env("TZ", "UTC")
        .env_remove("ATM_SOCKET")
        .output()
        .unwrap()
}

#[test]
fn file_send_fails_explicitly_on_an_old_daemon() {
    let e = env();
    std::fs::write(e.work.join("report.pdf"), b"%PDF-1.7").unwrap();
    let daemon = serve_once(
        &e.root,
        json!({"id":"atm", "error":{
            "code":"unknown_method", "message":"unknown method"
        }}),
    );
    let got = atm_utc(&e, &["send", "--attach", "report.pdf", "reader", "hello"]);
    let request = daemon.join().unwrap();
    assert_eq!(request["method"], "send.attach");
    assert_eq!(
        request["params"]["files"],
        json!([e.work.join("report.pdf")])
    );
    assert_eq!(got.status.code(), Some(1), "{got:?}");
    assert!(got.stdout.is_empty());
    assert_eq!(
        got.stderr,
        b"atm: this atmd does not support file attachments; update atmd\n"
    );
}

#[test]
fn send_help_explains_attachment_selection_and_limits() {
    let e = env();
    let got = atm_utc(&e, &["send", "--help"]);
    assert!(got.status.success(), "{got:?}");
    let out = String::from_utf8(got.stdout).unwrap();
    let help = out.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(help.contains("PNG, JPEG, GIF and WebP extensions select the picture path; without an extension, use the content signature."), "{out}");
    assert!(
        help.contains("Pictures are limited to 10 MiB each and 20 MiB together"),
        "{out}"
    );
    assert!(help.contains("--attach-file <PATH> Always attach as a plain file, regardless of extension or content"), "{out}");
}

#[test]
fn an_extensionless_gif_uses_the_existing_image_wire_format() {
    let e = env();
    std::fs::write(e.work.join("preview"), b"GIF89a").unwrap();
    let daemon = serve_once(
        &e.root,
        json!({"id":"1", "result":{
            "id":"m1", "to":"reader", "waiting":false
        }}),
    );
    let got = atm_utc(&e, &["send", "--attach", "preview", "reader", "hello"]);
    let request = daemon.join().unwrap();
    assert!(got.status.success(), "{got:?}");
    assert_eq!(request["method"], "send");
    assert_eq!(
        request["params"]["images"],
        json!([{"number": 1, "path": e.work.join("preview")}])
    );
    assert_eq!(request["params"]["body"], "hello\n[Image #1]");
    assert!(request["params"].get("files").is_none());
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// One agent's status as atmd gives it to a person.
fn agent(id: &str, work: Value, model: Option<&str>, summary: &str) -> Value {
    json!({"id": id, "harness": "claude", "model": model, "dir": format!("/work/{id}"), "summary": summary,
        "work": work, "context": null, "interrupt": true, "hold": null, "blocked": [], "unseen": 0})
}

/// One stored message as atmd writes it.
fn message(id: &str, from: &str, to: &str, body: &str, reply_to: Option<&str>) -> Value {
    json!({"id": id, "from": from, "to": to, "body": body, "reply_to": reply_to,
           "blocker": false, "notice": false, "at": 5})
}

fn result(value: Value) -> Value {
    json!({"id": "1", "result": value})
}

fn atm(e: &Env, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_atm"))
        .args(args)
        .current_dir(&e.work)
        .env("ATM_CORE_HOME", &e.root)
        .env_remove("ATM_SOCKET")
        .output()
        .unwrap()
}

/// `atm` with `input` on its standard input.
fn atm_with_input(e: &Env, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_atm"))
        .args(args)
        .current_dir(&e.work)
        .env("ATM_CORE_HOME", &e.root)
        .env_remove("ATM_SOCKET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn start_prints_id_and_pid() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "reviewer", "pid": 41237}}),
    );
    let out = atm(&e, &["start", "reviewer"]);
    assert_eq!(text(&out.stdout), "reviewer started (pid 41237)\n");
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "start");
    assert_eq!(sent["params"]["id"], "reviewer");
    let cwd = std::fs::canonicalize(&e.work).unwrap();
    assert_eq!(sent["params"]["dir"], json!(cwd));
}

#[test]
fn dir_is_sent_absolute() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "claude-1", "pid": 9}}),
    );
    let out = atm(&e, &["start", "--dir", "sub"]);
    assert_eq!(text(&out.stdout), "claude-1 started (pid 9)\n");

    let sent = server.join().unwrap();
    let sub = std::fs::canonicalize(e.work.join("sub")).unwrap();
    assert!(sub.is_absolute());
    assert_eq!(sent["params"]["dir"], json!(sub));
}

#[test]
fn stop_prints_stopped() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "reviewer", "was_running": true}}),
    );
    let out = atm(&e, &["stop", "reviewer"]);
    assert_eq!(text(&out.stdout), "reviewer stopped\n");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "stop");
    assert_eq!(sent["params"], json!({"id": "reviewer"}));
}

#[test]
fn stop_of_dead_entry_says_so() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "reviewer", "was_running": false}}),
    );
    let out = atm(&e, &["stop", "reviewer"]);
    assert_eq!(
        text(&out.stdout),
        "reviewer was not running; entry removed\n"
    );
    assert!(out.status.success());
    server.join().unwrap();
}

#[test]
fn daemon_error_is_reported() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "error": {"code": "conflict", "message": "reviewer is already running (pid 7)"}}),
    );
    let out = atm(&e, &["start", "reviewer"]);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        "atm: reviewer is already running (pid 7)\n"
    );
    assert_eq!(out.status.code(), Some(1));
    server.join().unwrap();
}

#[test]
fn no_daemon_is_reported() {
    let e = env();
    let out = atm(&e, &["stop", "reviewer"]);
    assert_eq!(
        text(&out.stderr),
        format!(
            "atm: atmd is not running (no daemon at {})\n",
            Paths::at(&e.root).socket().display()
        )
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn missing_dir_is_refused_without_connecting() {
    let e = env();
    let paths = Paths::at(&e.root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let out = atm(&e, &["start", "--dir", "nope"]);
    assert_eq!(text(&out.stderr), "atm: no such folder: nope\n");
    assert_eq!(out.status.code(), Some(1));
    match listener.accept() {
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        other => panic!("atm connected to the daemon: {other:?}"),
    }
}

#[test]
fn send_prints_the_id() {
    let e = env();
    let server = serve(
        &e.root,
        vec![result(
            json!({"id": "m17", "to": "reviewer", "waiting": false}),
        )],
        true,
    );
    let out = atm(&e, &["send", "reviewer", "look", "at  PR", "12"]);
    // Connector contract 1 (crates/channels/README.md): the first word is the new message's id.
    assert_eq!(text(&out.stdout), "m17 sent to reviewer\n");
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "send");
    assert_eq!(
        sent["params"],
        json!({"to": "reviewer", "body": "look at  PR 12", "blocker": false, "wait": false})
    );
}

#[test]
fn text_comes_from_stdin_when_no_words() {
    let e = env();
    let server = serve(
        &e.root,
        vec![result(
            json!({"id": "m17", "to": "reviewer", "waiting": false}),
        )],
        true,
    );
    let out = atm_with_input(&e, &["send", "reviewer"], "line one\n  'line' two\r\n\n");
    assert_eq!(text(&out.stdout), "m17 sent to reviewer\n");
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["params"]["body"], "line one\n  'line' two");
}

#[test]
fn send_reply_to_prints_the_id() {
    let e = env();
    let server = serve(
        &e.root,
        vec![result(
            json!({"id": "m19", "to": "reviewer", "waiting": false}),
        )],
        true,
    );
    let out = atm(&e, &["send", "--reply-to", "m18", "yes, see ADR 7"]);
    assert_eq!(text(&out.stdout), "m19 sent to reviewer\n");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "send");
    assert_eq!(
        sent["params"],
        json!({"reply_to": "m18", "body": "yes, see ADR 7", "blocker": false, "wait": false})
    );
}

#[test]
fn send_reply_to_with_a_name_is_refused_before_connecting() {
    let e = env();
    let paths = Paths::at(&e.root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let out = atm(&e, &["send", "--reply-to", "m18", "reviewer", "yes"]);
    assert_eq!(
        text(&out.stderr),
        "atm: --reply-to takes no NAME: the message goes to the other side of m18; put the message in quotes\n"
    );
    assert_eq!(out.status.code(), Some(1));
    match listener.accept() {
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        other => panic!("atm connected to the daemon: {other:?}"),
    }
}

#[test]
fn send_edits_takes_quoted_text_or_stdin_without_a_recipient() {
    for (args, input, expected) in [
        (
            &["send", "--edits", "m18", "corrected text"][..],
            "",
            "corrected text",
        ),
        (
            &["send", "--edits", "m18"][..],
            "line one\nline two\n",
            "line one\nline two",
        ),
    ] {
        let e = env();
        let server = serve_once(
            &e.root,
            result(json!({"id":"m19", "to":"reviewer", "waiting":false})),
        );
        let out = atm_with_input(&e, args, input);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let request = server.join().unwrap();
        assert_eq!(request["method"], "send");
        assert_eq!(
            request["params"],
            json!({"edits": "m18", "body": expected, "blocker": false, "wait": false})
        );
    }
}

#[test]
fn send_edits_cannot_be_combined_with_a_recipient_or_reply() {
    let e = env();
    let out = atm(&e, &["send", "--edits", "m18", "reviewer", "corrected"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("--edits takes no NAME"));
    let out = atm(
        &e,
        &["send", "--edits", "m18", "--reply-to", "m17", "corrected"],
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("cannot be used with"));
    assert!(!Paths::at(&e.root).socket().exists());
}

#[test]
fn reply_is_not_a_command() {
    let e = env();
    let out = atm(&e, &["reply", "m18", "yes"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("unrecognized subcommand 'reply'"));
}

#[test]
fn waiting_send_prints_the_answer() {
    let e = env();
    let answer = message(
        "m20",
        "reviewer",
        "@ada",
        "Approve.\nTests pass.",
        Some("m17"),
    );
    let server = serve(
        &e.root,
        vec![
            result(json!({"id": "m17", "to": "reviewer", "waiting": true})),
            result(json!({"reply": answer})),
        ],
        true,
    );
    let out = atm(&e, &["send", "reviewer", "--wait", "look at PR 12"]);
    assert_eq!(
        text(&out.stdout),
        "m17 sent to reviewer\nreviewer: Approve.\nTests pass.\n"
    );
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(
        sent["params"],
        json!({"to": "reviewer", "body": "look at PR 12", "blocker": false, "wait": true})
    );
}

#[test]
fn waiting_send_answered_by_a_notice_fails() {
    let e = env();
    let mut notice = message(
        "m19",
        "chief",
        "reviewer",
        "chief stopped before answering",
        Some("m18"),
    );
    notice["notice"] = json!(true);
    let server = serve(
        &e.root,
        vec![
            result(json!({"id": "m18", "to": "chief", "waiting": true})),
            result(json!({"reply": notice})),
        ],
        true,
    );
    let out = atm(&e, &["send", "chief", "--blocker", "is it intentional?"]);
    assert_eq!(
        text(&out.stdout),
        "m18 sent to chief\nchief stopped before answering\n"
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(out.status.code(), Some(1));

    let sent = server.join().unwrap();
    assert_eq!(
        sent["params"],
        json!({"to": "chief", "body": "is it intentional?", "blocker": true, "wait": true})
    );
}

#[test]
fn waiting_send_without_an_answer_says_so() {
    let e = env();
    let server = serve(
        &e.root,
        vec![
            result(json!({"id": "m17", "to": "reviewer", "waiting": true})),
            result(json!({"reply": null})),
        ],
        true,
    );
    let out = atm(&e, &["send", "--wait", "reviewer", "hi"]);
    assert_eq!(
        text(&out.stdout),
        "m17 sent to reviewer\nno answer yet to m17; any later reply will arrive as a message\n"
    );
    assert!(out.status.success());
    server.join().unwrap();
}

#[test]
fn an_urgent_send_need_not_wait() {
    let e = env();
    // With --no-wait the command leaves after the first line: the answer comes like any message.
    let server = serve(
        &e.root,
        vec![result(
            json!({"id": "m19", "to": "chief", "waiting": false}),
        )],
        true,
    );
    let out = atm(
        &e,
        &[
            "send",
            "chief",
            "--blocker",
            "--no-wait",
            "stop, wrong file",
        ],
    );
    assert_eq!(text(&out.stdout), "m19 sent to chief\n");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        server.join().unwrap()["params"],
        json!({"to": "chief", "body": "stop, wrong file", "blocker": true, "wait": false})
    );
    // --no-wait means nothing without --blocker, and contradicts --wait.
    for args in [
        &["send", "chief", "--no-wait", "hi"][..],
        &["send", "chief", "--blocker", "--no-wait", "--wait", "hi"],
    ] {
        let out = atm(&e, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn quiet_for_a_while() {
    let e = env();
    let server = serve(&e.root, vec![result(json!({"until": 1_200_005}))], true);
    let out = atm(&e, &["quiet", "20m"]);
    assert_eq!(
        text(&out.stdout),
        "quiet for 20m, or until this turn ends\n"
    );
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "quiet");
    assert_eq!(sent["params"], json!({"for_ms": 1_200_000}));
}

#[test]
fn quiet_off() {
    let e = env();
    let server = serve(&e.root, vec![result(json!({"until": null}))], true);
    let out = atm(&e, &["quiet", "off"]);
    assert_eq!(text(&out.stdout), "quiet is off\n");
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["params"], json!({"for_ms": null}));
}

#[test]
fn bad_duration_is_refused_without_connecting() {
    let e = env();
    let paths = Paths::at(&e.root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let out = atm(&e, &["quiet", "5d"]);
    assert_eq!(
        text(&out.stderr),
        "atm: bad duration '5d': use 90s, 20m or 1h\n"
    );
    assert_eq!(out.status.code(), Some(1));
    match listener.accept() {
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        other => panic!("atm connected to the daemon: {other:?}"),
    }
}

fn entry(id: &str, running: bool, seat: bool, summary: &str) -> Value {
    json!({"id": id, "running": running, "seat": seat, "summary": summary})
}

/// chief working for 3 minutes on an edit, reviewer idle.
fn two_agents() -> Value {
    let working = json!({"state": "working", "since": now_ms() - 200_000, "step": "Edit src/a.rs",
        "message": "m4", "from": "@ada"});
    json!({"agents": [
        agent("chief", working, Some("opus"), "Leads"),
        agent("reviewer", json!({"state": "idle"}), None, "Reviews PRs"),
    ]})
}

#[test]
fn list_prints_work_elapsed_step_model_and_summary() {
    let e = env();
    let server = serve_each(&e.root, vec![vec![result(two_agents())]]);
    let out = atm(&e, &["list"]);
    assert_eq!(
        text(&out.stdout),
        format!(
            "chief     working 3m  Edit src/a.rs  opus  Leads\nreviewer  idle{}Reviews PRs\n",
            " ".repeat(29)
        )
    );
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent[0]["method"], "status");
    assert_eq!(sent[0]["params"], json!({"follow": false}));
}

#[test]
fn list_all_adds_the_stopped_seats_and_seat_list_asks_for_them() {
    let e = env();
    let seats = result(json!({"ids": ["chief"], "entries": [
        entry("chief", true, true, "Leads"),
        entry("tester", false, true, "Tests"),
    ]}));
    let server = serve_each(
        &e.root,
        vec![vec![result(two_agents())], vec![seats.clone()]],
    );
    let out = atm(&e, &["list", "-a"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.ends_with(&format!("\ntester    stopped{}Tests\n", " ".repeat(26))),
        "{stdout:?}"
    );
    assert_eq!(stdout.lines().count(), 3);
    let sent = server.join().unwrap();
    assert_eq!(sent[1]["method"], "list");
    assert_eq!(sent[1]["params"], json!({"all": true}));

    std::fs::remove_file(Paths::at(&e.root).socket()).unwrap();
    let server = serve_once(&e.root, seats);
    let out = atm(&e, &["seat", "list"]);
    assert_eq!(
        text(&out.stdout),
        "chief   running  Leads\ntester  stopped  Tests\n"
    );
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "list");
    assert_eq!(sent["params"], json!({"all": true}));
}

#[test]
fn list_context_column_leaves_unknown_and_stopped_cells_empty() {
    let e = env();
    let mut a = agent("a", json!({"state": "idle"}), Some("opus"), "Leads");
    a["context"] = json!(15);
    a["context_tokens"] = json!(151_500);
    a["context_window"] = json!(1_000_000);
    let b = agent("b", json!({"state": "idle"}), None, "Reviews");
    let c = entry("c", false, true, "Tests");
    let server = serve_each(
        &e.root,
        vec![
            vec![result(json!({"agents": [a, b]}))],
            vec![result(json!({"ids": [], "entries": [c]}))],
        ],
    );
    let out = atm(&e, &["list", "--all"]);
    assert!(out.status.success());
    assert_eq!(
        text(&out.stdout),
        "a  idle     opus  152k  Leads\nb  idle                 Reviews\nc  stopped              Tests\n"
    );
    server.join().unwrap();
}

#[test]
fn list_json_prints_one_object_per_agent_and_stopped_seat() {
    let e = env();
    let status = two_agents();
    let server = serve_each(
        &e.root,
        vec![
            vec![result(status.clone())],
            vec![result(
                json!({"ids": [], "entries": [entry("tester", false, true, "Tests")]}),
            )],
        ],
    );
    let out = atm(&e, &["list", "--all", "--json"]);
    let lines: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            status["agents"][0].clone(),
            status["agents"][1].clone(),
            entry("tester", false, true, "Tests")
        ]
    );
    server.join().unwrap();
}

#[test]
fn empty_list_prints_nothing() {
    let e = env();
    let server = serve_each(&e.root, vec![vec![result(json!({"agents": []}))]]);
    let out = atm(&e, &["list"]);
    assert_eq!(text(&out.stdout), "");
    assert!(out.status.success());
    server.join().unwrap();
}

/// What a daemon paired with three others answers to `peer.list`: one answered, one could not be reached
/// since 12:03 UTC, one refused.
fn three_peers() -> Value {
    let noon = 1_764_849_600_000_u64; // 2025-12-04T12:00:00Z
    json!({
        "door": {"address": "127.0.0.1:7411", "listening": true},
        "peers": [
            {"name": "south", "state": "answered", "agents": [
                {"id": "builder", "summary": "Builds the door"},
                {"id": "qa", "summary": ""},
            ]},
            {"name": "east", "state": "unreachable", "since": noon + 180_000},
            {"name": "west", "state": "refused", "since": noon},
        ],
    })
}

/// What `atm list` prints for `two_agents`, as it did before there were peers.
fn two_agent_rows() -> String {
    format!(
        "chief     working 3m  Edit src/a.rs  opus  Leads\nreviewer  idle{}Reviews PRs\n",
        " ".repeat(29)
    )
}

#[test]
fn list_prints_the_paired_daemons_agents_after_its_own() {
    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(two_agents())], vec![result(three_peers())]],
    );
    let out = atm_utc(&e, &["list"]);
    assert_eq!(
        text(&out.stdout),
        format!(
            "{}builder@south  running  Builds the door\n\
             qa@south       running\n\
             east: unreachable since 12:03\n\
             west: refused (check the key, the names and the address on both sides)\n",
            two_agent_rows()
        )
    );
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent[0]["method"], "status");
    assert_eq!(sent[1]["method"], "peer.list");
    assert_eq!(sent[1]["params"], json!({}));
}

#[test]
fn list_json_prints_a_line_per_remote_agent_and_per_peer_that_did_not_answer() {
    let e = env();
    let status = two_agents();
    let server = serve_each(
        &e.root,
        vec![vec![result(status.clone())], vec![result(three_peers())]],
    );
    let out = atm(&e, &["list", "--json"]);
    let lines: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let noon = 1_764_849_600_000_u64;
    assert_eq!(
        lines,
        [
            status["agents"][0].clone(),
            status["agents"][1].clone(),
            json!({"peer": "south", "id": "builder", "running": true, "summary": "Builds the door"}),
            json!({"peer": "south", "id": "qa", "running": true, "summary": ""}),
            json!({"peer": "east", "state": "unreachable", "since": noon + 180_000}),
            json!({"peer": "west", "state": "refused", "since": noon}),
        ]
    );
    assert_eq!(text(&out.stderr), "");
    server.join().unwrap();
}

#[test]
fn list_keeps_other_peers_when_a_peer_state_or_delivery_hold_is_new() {
    let peers = json!({"peers": [
        {"name": "north", "state": "future_state", "extra": [1, 2],
         "queue": {"waiting": 1, "held": {"kind": "at_peer"}}},
        {"name": "east", "state": "answered", "agents": [],
         "queue": {"waiting": 2, "held": {"kind": "future_hold", "extra": true}}},
        {"name": "south", "state": "answered", "agents": [
            {"id": "builder", "summary": "Builds the door"},
        ]},
    ]});
    for args in [&["list"][..], &["list", "--json"]] {
        let e = env();
        let server = serve_each(
            &e.root,
            vec![vec![result(two_agents())], vec![result(peers.clone())]],
        );
        let out = atm_utc(&e, args);
        server.join().unwrap();
        assert!(out.status.success());
        assert_eq!(text(&out.stderr), "");
        let stdout = text(&out.stdout);
        if args.contains(&"--json") {
            let rows: Vec<Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                &rows[2..],
                &[
                    json!({"peer": "north", "state": "unknown"}),
                    json!({"peer": "north", "state": "queued",
                           "queue": {"waiting": 1, "held": {"kind": "at_peer"}}}),
                    json!({"peer": "east", "state": "queued",
                           "queue": {"waiting": 2, "held": {"kind": "unknown"}}}),
                    json!({"peer": "south", "id": "builder", "running": true,
                           "summary": "Builds the door"}),
                ],
            );
        } else {
            assert_eq!(
                stdout,
                format!(
                    "{}north: unknown state (update atm), 1 message waiting\n\
                     east: 2 messages waiting: unknown delivery state (update atm)\n\
                     builder@south  running  Builds the door\n",
                    two_agent_rows()
                )
            );
        }
    }
}

#[test]
fn list_says_in_one_line_that_its_own_door_is_not_listening() {
    let closed = json!({
        "door": {"address": "127.0.0.1:7411", "listening": false,
                 "reason": "Address already in use (os error 98)"},
        "peers": [],
    });
    let line =
        "the peer door is not listening on 127.0.0.1:7411: Address already in use (os error 98)\n";

    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(two_agents())], vec![result(closed.clone())]],
    );
    let out = atm(&e, &["list"]);
    assert_eq!(text(&out.stdout), format!("{}{line}", two_agent_rows()));
    assert_eq!(text(&out.stderr), "");
    server.join().unwrap();

    // With --json the rows stay JSON, and the line goes where a person reads it.
    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(json!({"agents": []}))], vec![result(closed)]],
    );
    let out = atm(&e, &["list", "--json"]);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), line);
    assert!(out.status.success());
    server.join().unwrap();
}

#[test]
fn list_says_in_one_line_each_what_is_off_and_why() {
    // A peer whose key file was refused, beside one that answered.
    let one_off = json!({
        "door": {"address": "127.0.0.1:7411", "listening": true},
        "peers": [
            {"name": "south", "state": "answered", "agents": [{"id": "qa", "summary": ""}]},
            {"name": "east", "state": "off", "reason": "its key file has mode 0644; it must be 0600"},
        ],
    });
    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(two_agents())], vec![result(one_off.clone())]],
    );
    let out = atm(&e, &["list"]);
    assert_eq!(
        text(&out.stdout),
        format!(
            "{}qa@south  running\neast: off (its key file has mode 0644; it must be 0600)\n",
            two_agent_rows()
        )
    );
    assert_eq!(text(&out.stderr), "");
    server.join().unwrap();

    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(json!({"agents": []}))], vec![result(one_off)]],
    );
    let out = atm(&e, &["list", "--json"]);
    let lines: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            json!({"peer": "south", "id": "qa", "running": true, "summary": ""}),
            json!({"peer": "east", "state": "off",
                   "reason": "its key file has mode 0644; it must be 0600"}),
        ]
    );
    assert_eq!(text(&out.stderr), "");
    server.join().unwrap();

    // The whole section refused: one line, and with --json it goes where a person reads it.
    let all_off = json!({"off": "two peers share one key", "peers": []});
    let line = "federation: off (two peers share one key)\n";
    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(two_agents())], vec![result(all_off.clone())]],
    );
    let out = atm(&e, &["list"]);
    assert_eq!(text(&out.stdout), format!("{}{line}", two_agent_rows()));
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());
    server.join().unwrap();

    let e = env();
    let server = serve_each(
        &e.root,
        vec![vec![result(json!({"agents": []}))], vec![result(all_off)]],
    );
    let out = atm(&e, &["list", "--json"]);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), line);
    assert!(out.status.success());
    server.join().unwrap();
}

#[test]
fn list_prints_its_own_rows_before_the_paired_daemons_have_answered() {
    let e = env();
    let paths = Paths::at(&e.root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let (rows_read, wait) = std::sync::mpsc::channel::<()>();
    // The daemon answers `status` at once and holds its answer to `peer.list` until the test has read the
    // local rows from atm, as a daemon does whose peer is slow.
    let server = std::thread::spawn(move || {
        let answer = |reply: Value, hold: bool| {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let held = !hold || wait.recv_timeout(Duration::from_secs(60)).is_ok();
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            conn.write_all(&out).unwrap();
            held
        };
        answer(result(two_agents()), false);
        answer(result(three_peers()), true)
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_atm"))
        .arg("list")
        .current_dir(&e.work)
        .env("ATM_CORE_HOME", &e.root)
        .env("TZ", "UTC")
        .env_remove("ATM_SOCKET")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut rows = vec![0; two_agent_rows().len()];
    stdout.read_exact(&mut rows).unwrap();
    assert_eq!(text(&rows), two_agent_rows());
    rows_read.send(()).unwrap();
    assert!(
        server.join().unwrap(),
        "the local rows came only after the paired daemons had answered"
    );
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert!(rest.starts_with("builder@south  running"), "{rest}");
    assert!(child.wait().unwrap().success());
}

#[test]
fn list_without_federation_prints_byte_for_byte_what_it_did_before_there_were_peers() {
    // A daemon with no [federation] section, and a daemon from before the request existed.
    let unknown =
        json!({"id": "1", "error": {"code": "unknown_method", "message": "unknown method"}});
    for answer in [result(json!({"peers": []})), unknown] {
        let e = env();
        let server = serve_each(
            &e.root,
            vec![vec![result(two_agents())], vec![answer.clone()]],
        );
        let out = atm(&e, &["list"]);
        assert_eq!(text(&out.stdout), two_agent_rows(), "{answer}");
        assert_eq!(text(&out.stderr), "", "{answer}");
        assert!(out.status.success());
        server.join().unwrap();

        let e = env();
        let status = two_agents();
        let server = serve_each(&e.root, vec![vec![result(status.clone())], vec![answer]]);
        let out = atm(&e, &["list", "--json"]);
        let lines: Vec<Value> = text(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines, status["agents"].as_array().unwrap().as_slice());
        assert_eq!(text(&out.stderr), "");
        server.join().unwrap();
    }
}

#[test]
fn list_still_lists_when_the_paired_daemons_cannot_be_asked() {
    let e = env();
    let failed = json!({"id": "1", "error": {"code": "internal", "message": "no threads left"}});
    let server = serve_each(&e.root, vec![vec![result(two_agents())], vec![failed]]);
    let out = atm(&e, &["list"]);
    assert_eq!(text(&out.stdout), two_agent_rows());
    assert_eq!(
        text(&out.stderr),
        "atm: the paired daemons were not asked: no threads left\n"
    );
    assert!(out.status.success());
    server.join().unwrap();
}

/// A turn of chief's: started by Ada's m4 at 12:00 UTC, a read, its result, the answer.
fn a_turn() -> Vec<Value> {
    let noon = 1_764_849_600_000_u64; // 2025-12-04T12:00:00Z
    vec![
        result(json!({"turn": {"turn": 2, "at": noon, "message": "m4", "from": "@ada"}})),
        result(
            json!({"step": {"n": 5, "turn": 2, "kind": "thinking", "text": "Look first.\nThen act."}}),
        ),
        result(
            json!({"step": {"n": 6, "turn": 2, "kind": "tool_call", "tool": "Read", "label": "src/a.rs"}}),
        ),
        result(
            json!({"step": {"n": 7, "turn": 2, "kind": "tool_result", "call": 6, "ok": true, "size": 2048}}),
        ),
        result(json!({"step": {"n": 8, "turn": 2, "kind": "text", "text": "Done."}})),
        result(
            json!({"ended": {"turn": 2, "at": noon + 90_000, "how": {"kind": "interrupted", "by": "@ada"}}}),
        ),
    ]
}

#[test]
fn trace_prints_a_turn_as_plain_text() {
    let e = env();
    let mut lines = a_turn();
    lines.push(result(json!({"end": true})));
    let server = serve_each(&e.root, vec![lines]);
    let out = atm_utc(&e, &["trace", "chief", "--turns", "2"]);
    assert_eq!(
        text(&out.stdout),
        "turn 2  12:00  m4 from @ada\n  5 thinking  Look first. ⏎ Then act.\n  6 Read  src/a.rs\n  \
         7 result of 6  ok, 2.0 KB\n  8 text  Done.\nturn 2 ended 12:01: interrupted by @ada\n"
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let sent = server.join().unwrap();
    assert_eq!(sent[0]["method"], "trace");
    assert_eq!(
        sent[0]["params"],
        json!({"id": "chief", "follow": false, "turns": 2, "before": null})
    );
}

#[test]
fn trace_keeps_to_its_last_lines_and_json_prints_every_line() {
    let e = env();
    let mut lines: Vec<Value> = (1..=250)
        .map(|n| {
            result(json!({"step": {"n": n, "turn": 1, "kind": "text", "text": format!("t{n}")}}))
        })
        .collect();
    lines.push(result(json!({"end": true})));
    let server = serve_each(&e.root, vec![lines.clone(), lines]);
    let out = atm(&e, &["trace", "chief"]);
    let stdout = text(&out.stdout);
    assert!(stdout
        .starts_with("(50 earlier lines not shown; --json prints them all)\n  51 text  t51\n"));
    assert_eq!(stdout.lines().count(), 201);
    let out = atm(&e, &["trace", "chief", "--json"]);
    assert_eq!(text(&out.stdout).lines().count(), 251, "the end line too");
    server.join().unwrap();
}

#[test]
fn trace_follow_prints_the_backlog_then_each_line_as_it_comes() {
    let e = env();
    let turn = a_turn();
    let mut lines = vec![turn[0].clone(), result(json!({"live": true}))];
    lines.extend(turn[1..].iter().cloned());
    lines.push(result(json!({"end": true})));
    let server = serve_each(&e.root, vec![lines]);
    let out = atm_utc(&e, &["trace", "chief", "--follow"]);
    assert_eq!(text(&out.stdout).lines().count(), 6);
    assert!(text(&out.stdout).starts_with("turn 2  12:00  m4 from @ada\n  5 thinking"));
    assert_eq!(server.join().unwrap()[0]["params"]["follow"], true);
}

#[test]
fn interrupt_says_what_is_held() {
    let e = env();
    let noon = 1_764_849_600_000_u64;
    let server = serve_each(
        &e.root,
        vec![
            vec![result(
                json!({"id": "chief", "turn": 2, "held_until": noon}),
            )],
            vec![result(
                json!({"id": "chief", "turn": 3, "held_until": null}),
            )],
            vec![
                json!({"id": "1", "error": {"code": "refused", "message": "chief is idle: no turn to interrupt"}}),
            ],
        ],
    );
    let out = atm_utc(&e, &["interrupt", "chief"]);
    assert_eq!(
        text(&out.stdout),
        "chief's turn 2 was interrupted; what waits for it is held for you until 12:00, or until you write to it\n"
    );
    let out = atm_utc(&e, &["interrupt", "chief"]);
    assert_eq!(text(&out.stdout), "chief's turn 3 was interrupted\n");
    let out = atm_utc(&e, &["interrupt", "chief"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "atm: chief is idle: no turn to interrupt\n"
    );
    let sent = server.join().unwrap();
    assert_eq!(sent[0]["method"], "interrupt");
    assert_eq!(sent[0]["params"], json!({"id": "chief"}));
}

#[test]
fn seen_prints_what_is_still_unseen() {
    let e = env();
    let server = serve_each(&e.root, vec![vec![result(json!({"unseen": 2}))]]);
    let out = atm(&e, &["seen", "chief", "m40"]);
    assert_eq!(text(&out.stdout), "2 unseen from chief\n");
    let sent = server.join().unwrap();
    assert_eq!(sent[0]["method"], "seen");
    assert_eq!(sent[0]["params"], json!({"with": "chief", "up_to": "m40"}));
}

#[test]
fn history_prints_each_message() {
    let e = env();
    let server = serve(
        &e.root,
        vec![
            result(json!({"message": message("m17", "@ada", "reviewer", "look at PR 12", None)})),
            result(json!({"message": message(
                "m20", "reviewer", "@ada", "Approve.\nTests pass.\n  Ship it.", Some("m17")
            )})),
            result(json!({"end": true})),
        ],
        true,
    );
    let out = atm(&e, &["history", "reviewer", "--last", "5"]);
    assert_eq!(
        text(&out.stdout),
        "m17  @ada  look at PR 12\n\
         m20  reviewer  Approve.  (reply to m17)\n    Tests pass.\n      Ship it.\n"
    );
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "history");
    assert_eq!(
        sent["params"],
        json!({"with": ["reviewer"], "last": 5, "follow": false})
    );
}

#[test]
fn history_follow_prints_until_atmd_closes() {
    let e = env();
    let server = serve(
        &e.root,
        vec![result(
            json!({"message": message("m17", "chief", "reviewer", "hi", None)}),
        )],
        false,
    );
    let out = atm(&e, &["history", "chief", "reviewer", "--follow"]);
    assert_eq!(text(&out.stdout), "m17  chief  hi\n");
    assert_eq!(
        text(&out.stderr),
        "atm: atmd closed the connection without a full reply\n"
    );
    assert_eq!(out.status.code(), Some(1));
    let sent = server.join().unwrap();
    assert_eq!(
        sent["params"],
        json!({"with": ["chief", "reviewer"], "last": null, "follow": true})
    );
}

#[test]
fn send_refusal_is_reported() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "error": {"code": "refused", "message": "that is you"}}),
    );
    let out = atm(&e, &["send", "reviewer", "hi"]);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "atm: that is you\n");
    assert_eq!(out.status.code(), Some(1));
    server.join().unwrap();
}

#[test]
fn an_error_after_sent_is_reported() {
    let e = env();
    let server = serve(
        &e.root,
        vec![
            result(json!({"id": "m17", "to": "reviewer", "waiting": true})),
            json!({"id": "1", "error": {"code": "internal", "message": "store failed"}}),
        ],
        true,
    );
    let out = atm(&e, &["send", "reviewer", "--wait", "hi"]);
    assert_eq!(text(&out.stdout), "m17 sent to reviewer\n");
    assert_eq!(text(&out.stderr), "atm: store failed\n");
    assert_eq!(out.status.code(), Some(1));
    server.join().unwrap();
}

#[test]
fn stdin_of_only_newlines_sends_nothing() {
    let e = env();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "error": {"code": "invalid_params", "message": "nothing to send"}}),
    );
    let out = atm_with_input(&e, &["send", "--reply-to", "m18"], "\n\r\n");
    assert_eq!(text(&out.stderr), "atm: nothing to send\n");
    assert_eq!(out.status.code(), Some(1));
    let sent = server.join().unwrap();
    assert_eq!(
        sent["params"],
        json!({"reply_to": "m18", "body": "", "blocker": false, "wait": false})
    );
}

#[test]
fn controls_pass_unchanged_when_not_a_terminal() {
    let body = "ok\u{1b}]0;title\u{7}\u{9b}2J";
    let e = env();
    let server = serve(
        &e.root,
        vec![
            result(json!({"message": message("m17", "chief", "reviewer", body, None)})),
            result(json!({"end": true})),
        ],
        true,
    );
    let out = atm(&e, &["history"]);
    assert_eq!(text(&out.stdout), format!("m17  chief  {body}\n"));
    server.join().unwrap();

    let e = env();
    let server = serve(
        &e.root,
        vec![
            result(json!({"id": "m17", "to": "chief", "waiting": true})),
            result(json!({"reply": message("m18", "chief", "@ada", body, Some("m17"))})),
        ],
        true,
    );
    let out = atm(&e, &["send", "chief", "--wait", "hi"]);
    assert_eq!(
        text(&out.stdout),
        format!("m17 sent to chief\nchief: {body}\n")
    );
    server.join().unwrap();
}

#[test]
fn start_with_agent_file_sends_grants_and_resolves_relative_paths() {
    let e = env();
    std::fs::write(
        e.work.join("chief.md"),
        r#"+++
id = "chief"
harness = "claude"
model = "claude-fable-5-2"
effort = "low"
dir = "sub"
wrapper = ["/bin/file-wrap"]
args = ["--file-arg"]
manage = true

[sandbox]
ro = ["docs", "~/keep-ro", "/abs/ro"]
rw = ["sub", "~/keep-rw", "/abs/rw"]
auth_dir = "~/.claude"
offline = true
git = "Chief <chief@local>"
env = { K = "V" }
+++
# Prose ignored
not valid toml [
"#,
    )
    .unwrap();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "chief", "pid": 12}}),
    );
    let out = atm(&e, &["start", "-f", "chief.md"]);
    assert_eq!(text(&out.stdout), "chief started (pid 12)\n");
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    let cwd = std::fs::canonicalize(&e.work).unwrap();
    let sub = std::fs::canonicalize(e.work.join("sub")).unwrap();
    assert_eq!(sent["method"], "start");
    assert_eq!(sent["params"]["id"], "chief");
    assert_eq!(sent["params"]["harness"], "claude");
    assert_eq!(sent["params"]["model"], "claude-fable-5-2");
    assert_eq!(sent["params"]["effort"], "low");
    assert_eq!(sent["params"]["dir"], json!(sub));
    assert_eq!(sent["params"]["wrapper"], json!(["/bin/file-wrap"]));
    assert_eq!(sent["params"]["args"], json!(["--file-arg"]));
    assert_eq!(sent["params"]["manage"], true);
    assert_eq!(
        sent["params"]["sandbox"],
        json!({
            "ro": [cwd.join("docs"), "~/keep-ro", "/abs/ro"],
            "rw": [cwd.join("sub"), "~/keep-rw", "/abs/rw"],
            "auth_dir": "~/.claude",
            "offline": true,
            "git": "Chief <chief@local>",
            "env": {"K": "V"},
        })
    );
}

#[test]
fn start_cli_overrides_agent_file_and_resolves_relative_auth_dir() {
    let e = env();
    std::fs::write(
        e.work.join("agent.toml"),
        r#"
id = "chief"
harness = "claude"
model = "opus"
effort = "low"
dir = "sub"
wrapper = ["/bin/file-wrap"]
args = ["--file-arg"]
manage = true

[sandbox]
ro = ["rel-ro"]
auth_dir = "~/.claude"
offline = true
"#,
    )
    .unwrap();
    let server = serve_once(
        &e.root,
        json!({"id": "1", "result": {"id": "worker", "pid": 34}}),
    );
    let out = atm(
        &e,
        &[
            "start",
            "worker",
            "-f",
            "agent.toml",
            "--harness",
            "pi",
            "--model",
            "luna",
            "--effort",
            "high",
            "--dir",
            ".",
            "--auth-dir",
            "alt-auth",
            "--wrapper",
            "/bin/cli-wrap",
            "--",
            "--cli-arg",
        ],
    );
    assert_eq!(text(&out.stdout), "worker started (pid 34)\n");
    assert_eq!(text(&out.stderr), "");
    assert!(out.status.success());

    let sent = server.join().unwrap();
    let cwd = std::fs::canonicalize(&e.work).unwrap();
    assert_eq!(sent["params"]["id"], "worker");
    assert_eq!(sent["params"]["harness"], "pi");
    assert_eq!(sent["params"]["model"], "luna");
    assert_eq!(sent["params"]["effort"], "high");
    assert_eq!(sent["params"]["dir"], json!(cwd));
    assert_eq!(sent["params"]["wrapper"], json!(["/bin/cli-wrap"]));
    assert_eq!(sent["params"]["args"], json!(["--cli-arg"]));
    assert_eq!(sent["params"]["manage"], true);
    assert_eq!(sent["params"]["sandbox"]["ro"], json!([cwd.join("rel-ro")]));
    assert_eq!(
        sent["params"]["sandbox"]["auth_dir"],
        json!(cwd.join("alt-auth"))
    );
    assert_eq!(sent["params"]["sandbox"]["offline"], true);
}

#[test]
fn bad_agent_file_is_refused_without_connecting() {
    let e = env();
    let paths = Paths::at(&e.root);
    std::fs::create_dir_all(paths.run()).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();

    let out = atm(&e, &["start", "-f", "missing.md"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("missing.md"));

    std::fs::write(e.work.join("bad.md"), "+++\nharness = \"claude\"\n").unwrap();
    let out = atm(&e, &["start", "-f", "bad.md"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("bad.md"));

    match listener.accept() {
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        other => panic!("atm connected to the daemon: {other:?}"),
    }
}

#[test]
fn start_with_seat_says_what_was_asked_for() {
    let e = env();
    let server = serve_once(&e.root, result(json!({"id": "reviewer", "pid": 3})));
    let out = atm(&e, &["start", "--seat", "reviewer"]);
    assert_eq!(text(&out.stdout), "reviewer started (pid 3)\n");
    let sent = server.join().unwrap();
    let cwd = std::fs::canonicalize(&e.work).unwrap();
    assert_eq!(sent["params"]["seat"], "reviewer");
    assert_eq!(sent["params"]["id"], Value::Null);
    assert_eq!(sent["params"]["dir"], json!(cwd));
    assert_eq!(sent["params"]["dir_explicit"], false);
    assert_eq!(sent["params"]["manage_explicit"], Value::Null);

    std::fs::write(e.work.join("a.toml"), "manage = false\n").unwrap();
    std::fs::remove_file(Paths::at(&e.root).socket()).unwrap();
    let server = serve_once(&e.root, result(json!({"id": "reviewer", "pid": 4})));
    let out = atm(
        &e,
        &[
            "start", "--seat", "reviewer", "-f", "a.toml", "--dir", "sub",
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let sent = server.join().unwrap();
    assert_eq!(sent["params"]["dir_explicit"], true);
    assert_eq!(sent["params"]["manage_explicit"], false);
    assert_eq!(sent["params"]["manage"], false);
}

fn seat_view(summary: &str) -> Value {
    json!({
        "name": "reviewer", "running": false, "summary": summary,
        "responsibilities": "Owns review.\nAnd tests.\n",
        "harness": "claude", "model": "opus", "dir": null, "manage": true,
        "sandbox": {"ro": [], "rw": [], "auth_dir": null, "offline": false, "git": null, "env": {}},
        "skills": [{"name": "tdd", "source": "shared", "dir": "/s/tdd"}],
        "mcps": [{"name": "gh", "source": "local", "server": {"command": "/bin/gh", "args": [], "env": {"T": "secret"}}}],
    })
}

#[test]
fn seat_show_prints_the_view() {
    let e = env();
    let mut view = seat_view("Reviews PRs");
    view["effort"] = json!("low");
    view["lead"] = json!("chief");
    let server = serve_once(&e.root, result(view));
    let out = atm(&e, &["seat", "show", "reviewer"]);
    assert_eq!(
        text(&out.stdout),
        "reviewer  stopped\n\
         summary: Reviews PRs\n\
         lead: chief\n\
         harness: claude\n\
         model: opus\n\
         effort: low\n\
         manage: true\n\
         sandbox: default\n\
         skills:\n  tdd  shared\n\
         mcps:\n  gh  local\n\
         soul: none\n\
         responsibilities:\n  Owns review.\n  And tests.\n"
    );
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.show");
    assert_eq!(sent["params"], json!({"name": "reviewer"}));
}

#[test]
fn seat_choices_prints_rows_and_json() {
    let e = env();
    let reply = json!({
        "rows": [
            {
                "kind": "skill",
                "name": "code-review",
                "description": "Review PRs",
                "source": "library",
                "current": true
            },
            {
                "kind": "model",
                "name": "opus",
                "description": "Latest Opus",
                "source": "harness",
                "current": true
            },
            {
                "kind": "effort",
                "name": "high",
                "description": "",
                "source": "harness",
                "current": false
            }
        ]
    });
    let server = serve_once(&e.root, result(reply.clone()));
    let out = atm(&e, &["seat", "choices", "reviewer"]);
    assert!(out.status.success());
    assert_eq!(
        text(&out.stdout),
        concat!(
            "* skill   code-review  library  Review PRs\n",
            "* model   opus         harness  Latest Opus\n",
            "  effort  high         harness\n",
        )
    );
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.choices");
    assert_eq!(sent["params"], json!({"name": "reviewer"}));

    let _ = std::fs::remove_file(Paths::at(&e.root).socket());
    let server = serve_once(&e.root, result(reply.clone()));
    let out = atm(&e, &["seat", "choices", "reviewer", "--json"]);
    assert!(out.status.success());
    let parsed: serde_json::Value = serde_json::from_str(text(&out.stdout).trim()).unwrap();
    assert_eq!(parsed, reply);
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.choices");
    assert_eq!(sent["params"], json!({"name": "reviewer"}));
}

#[test]
fn me_prints_who_is_asking() {
    let e = env();
    let paths = Paths::at(&e.root);
    for (reply, printed) in [
        (json!({"kind": "person", "address": "@ada"}), "@ada\n"),
        (
            json!({"kind": "agent", "id": "claude-1"}),
            "claude-1 (ephemeral)\n",
        ),
    ] {
        let _ = std::fs::remove_file(paths.socket());
        let server = serve_once(&e.root, result(reply));
        let out = atm(&e, &["me"]);
        assert_eq!(text(&out.stdout), printed);
        let sent = server.join().unwrap();
        assert_eq!(sent["method"], "me");
    }

    std::fs::remove_file(paths.socket()).unwrap();
    let mut seat = json!({"kind": "seat", "view": seat_view("S"),
        "notes_dir": "/n", "handover_path": "/n/handover.md", "local_skills_dir": "/k"});
    seat["view"]["running"] = json!(true);
    let server = serve_once(&e.root, result(seat));
    let out = atm(&e, &["me"]);
    let printed = text(&out.stdout);
    assert!(
        printed.starts_with("reviewer  running\nsummary: S\n"),
        "{printed}"
    );
    assert!(printed.ends_with("\nnotes: /n\nhandover: /n/handover.md\nlocal skills: /k\n"));
    server.join().unwrap();
}

#[test]
fn seat_new_sends_flags_over_the_agent_file() {
    let e = env();
    std::fs::write(e.work.join("resp.md"), "Owns review.\n").unwrap();
    std::fs::write(e.work.join("soul.md"), "Write plainly.\n").unwrap();
    std::fs::write(
        e.work.join("seat.toml"),
        "harness = \"pi\"\nmodel = \"luna\"\neffort = \"medium\"\ndir = \"sub\"\nmanage = true\n\
         [sandbox]\nro = [\"docs\"]\nrw = [\"drafts\"]\noffline = true\n",
    )
    .unwrap();
    let server = serve_once(&e.root, result(json!({})));
    let out = atm(
        &e,
        &[
            "seat",
            "new",
            "reviewer",
            "--summary",
            "Reviews PRs",
            "--lead",
            "chief",
            "--responsibilities-file",
            "resp.md",
            "--soul-file",
            "soul.md",
            "--harness",
            "claude",
            "--effort",
            "low",
            "--skill",
            "tdd",
            "--skill",
            "review",
            "--mcp",
            "gh",
            "--ro",
            "docs",
            "--ro",
            "~/manuals",
            "--rw",
            "output",
            "-f",
            "seat.toml",
        ],
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(
        text(&out.stdout),
        format!(
            "seat reviewer created at {}\n",
            Paths::at(&e.root)
                .seat(&"reviewer".parse().unwrap())
                .display()
        )
    );
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.new");
    let cwd = std::fs::canonicalize(&e.work).unwrap();
    let p = &sent["params"];
    assert_eq!(p["name"], "reviewer");
    assert_eq!(p["summary"], "Reviews PRs");
    assert_eq!(p["lead"], "chief");
    assert_eq!(p["responsibilities"], "Owns review.\n");
    assert_eq!(p["soul"], "Write plainly.\n");
    assert_eq!(p["harness"], "claude");
    assert_eq!(p["model"], "luna");
    assert_eq!(p["effort"], "low");
    assert_eq!(p["dir"], json!(cwd.join("sub")));
    assert_eq!(p["skills"], json!(["tdd", "review"]));
    assert_eq!(p["mcps"], json!(["gh"]));
    assert_eq!(p["manage"], true);
    assert_eq!(p["sandbox"]["ro"], json!([cwd.join("docs"), "~/manuals"]));
    assert_eq!(
        p["sandbox"]["rw"],
        json!([cwd.join("drafts"), cwd.join("output")])
    );
    assert_eq!(p["sandbox"]["offline"], true);
}

#[test]
fn seat_new_refuses_an_agent_file_with_launch_only_fields() {
    let e = env();
    std::fs::write(e.work.join("a.toml"), "args = [\"-p\"]\n").unwrap();
    let out = atm(&e, &["seat", "new", "x", "-f", "a.toml"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("harness, model, effort, dir, manage and [sandbox] only"));
    assert!(!Paths::at(&e.root).socket().exists());
}

#[test]
fn seat_update_sends_only_what_was_named() {
    let e = env();
    let mut view = seat_view("");
    view["running"] = json!(true);
    let server = serve_once(&e.root, result(view));
    let out = atm(
        &e,
        &[
            "seat",
            "update",
            "reviewer",
            "--model",
            "opus",
            "--effort",
            "high",
            "--dir",
            "~/w",
            "--no-manage",
        ],
    );
    assert_eq!(text(&out.stdout), "seat reviewer updated\n");
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.update");
    assert_eq!(
        sent["params"],
        json!({"name": "reviewer", "summary": null, "responsibilities": null, "model": "opus", "effort": "high",
               "dir": "~/w", "skills": null, "mcps": null, "manage": false})
    );
}

#[test]
fn seat_update_sends_folder_patches_and_notes_when_running() {
    for running in [false, true] {
        let e = env();
        let mut view = seat_view("");
        view["running"] = json!(running);
        let server = serve_once(&e.root, result(view));
        let out = atm(
            &e,
            &[
                "seat",
                "update",
                "reviewer",
                "--ro",
                "docs",
                "--ro",
                "~/manuals",
                "--rw",
                "drafts",
                "--rw",
                "/abs/out",
                "--drop",
                "old",
                "--drop",
                "/abs/old",
            ],
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        let mut expected = "seat reviewer updated\n".to_owned();
        if running {
            expected.push_str(
                "reviewer is running; the folder change takes effect at its next start\n",
            );
        }
        assert_eq!(text(&out.stdout), expected);
        let sent = server.join().unwrap();
        assert_eq!(sent["method"], "seat.update");
        let p = &sent["params"];
        let cwd = std::fs::canonicalize(&e.work).unwrap();
        assert_eq!(p["ro_add"], json!([cwd.join("docs"), "~/manuals"]));
        assert_eq!(p["rw_add"], json!([cwd.join("drafts"), "/abs/out"]));
        assert_eq!(p["drop"], json!([cwd.join("old"), "/abs/old"]));
        assert!(p.get("sandbox").is_none());
    }
}

#[test]
fn seat_update_lead_flags_set_or_clear_and_conflict() {
    for (flags, lead) in [
        (&["--lead", "chief"][..], json!("chief")),
        (&["--no-lead"][..], Value::Null),
    ] {
        let e = env();
        let server = serve_once(&e.root, result(seat_view("")));
        let args = [&["seat", "update", "reviewer"][..], flags].concat();
        let out = atm(&e, &args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let sent = server.join().unwrap();
        assert_eq!(sent["method"], "seat.update");
        assert_eq!(sent["params"].get("lead"), Some(&lead));
    }

    let e = env();
    let out = atm(
        &e,
        &["seat", "update", "reviewer", "--lead", "chief", "--no-lead"],
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("cannot be used with"));
    let out = atm(&e, &["seat", "new", "reviewer", "--lead", "@ada"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("invalid id"));
    assert!(!Paths::at(&e.root).socket().exists());
}

#[test]
fn seat_update_soul_file_sends_empty_string_to_clear() {
    let e = env();
    std::fs::write(e.work.join("empty.md"), "").unwrap();
    let server = serve_once(&e.root, result(seat_view("")));
    let out = atm(
        &e,
        &["seat", "update", "reviewer", "--soul-file", "empty.md"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.update");
    assert_eq!(sent["params"]["soul"], "");
}

#[test]
fn seat_rm_prints_removed() {
    let e = env();
    let server = serve_once(
        &e.root,
        result(json!({"name": "reviewer", "removed": true})),
    );
    let out = atm(&e, &["seat", "rm", "reviewer"]);
    assert_eq!(text(&out.stdout), "seat reviewer removed\n");
    assert!(out.status.success());
    let sent = server.join().unwrap();
    assert_eq!(sent["method"], "seat.rm");
    assert_eq!(sent["params"], json!({"name": "reviewer"}));
}

#[test]
fn history_json_line_format() {
    let minimal = Message {
        via_channel: None,
        origin: None,
        id: "m17".parse().unwrap(),
        from: "@ada".parse().unwrap(),
        to: "reviewer".parse().unwrap(),
        body: "look\nat PR 12".into(),
        reply_to: None,
        also_answers: Vec::new(),
        edits: None,
        withdrawn: false,
        blocker: false,
        fyi: false,
        notice: false,
        final_text: false,
        firing: None,
        images: vec![],
        files: vec![],
        at: 5,
        sent_at: None,
    };
    let full = Message {
        id: "m18".parse().unwrap(),
        body: "updated [Image #1]".into(),
        reply_to: Some("m16".parse().unwrap()),
        edits: Some(minimal.id),
        withdrawn: true,
        blocker: true,
        fyi: false,
        notice: true,
        final_text: true,
        firing: Some(Firing {
            schedule: "s3".parse().unwrap(),
            for_: "@ada".parse().unwrap(),
            due: 6,
            attempt: 2,
            check: None,
        }),
        images: vec![Image {
            number: 1,
            media_type: "image/png".into(),
            bytes: 123,
        }],
        at: 7,
        sent_at: Some(4),
        ..minimal.clone()
    };
    // One stop notice for several unanswered messages: `reply_to` anchors it, `also_answers` names the rest.
    let grouped = Message {
        id: "m19".parse().unwrap(),
        from: "reviewer".parse().unwrap(),
        to: "@ada".parse().unwrap(),
        body: "reviewer stopped before answering".into(),
        reply_to: Some(minimal.id),
        also_answers: vec![full.id, "m12".parse().unwrap()],
        notice: true,
        at: 8,
        ..minimal.clone()
    };
    let fyi = Message {
        id: "m20".parse().unwrap(),
        body: "for later".into(),
        fyi: true,
        at: 9,
        ..minimal.clone()
    };
    // Connector contract 1 (crates/channels/README.md): the names, order of presence and types below are what
    // outside programs read. Changing a line here means the contract's version changes.
    let expected = concat!(
        r#"{"v":1,"id":"m17","from":"@ada","to":"reviewer","body":"look\nat PR 12","reply_to":null,"#,
        r#""blocker":false,"notice":false,"final_text":false,"at":5}"#,
        "\n",
        r#"{"v":1,"id":"m18","from":"@ada","to":"reviewer","body":"updated [Image #1]","reply_to":"m16","#,
        r#""edits":"m17","withdrawn":true,"blocker":true,"notice":true,"final_text":true,"#,
        r#""firing":{"schedule":"s3","for":"@ada","due":6,"try":2},"#,
        r#""images":[{"number":1,"media_type":"image/png","bytes":123}],"at":7,"sent_at":4}"#,
        "\n",
        r#"{"v":1,"id":"m19","from":"reviewer","to":"@ada","body":"reviewer stopped before answering","#,
        r#""reply_to":"m17","also_answers":["m18","m12"],"blocker":false,"notice":true,"#,
        r#""final_text":false,"at":8}"#,
        "\n",
        r#"{"v":1,"id":"m20","from":"@ada","to":"reviewer","body":"for later","reply_to":null,"#,
        r#""blocker":false,"fyi":true,"notice":false,"final_text":false,"at":9}"#,
        "\n",
    );

    for follow in [false, true] {
        let e = env();
        let server = serve(
            &e.root,
            vec![
                result(json!({"message": minimal})),
                result(json!({"message": full})),
                result(json!({"message": grouped})),
                result(json!({"message": fyi})),
                result(json!({"end": true})),
            ],
            true,
        );
        let mut args = vec!["history", "reviewer", "--json"];
        if follow {
            args.push("--follow");
        }
        let out = atm(&e, &args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), expected);
        assert_eq!(server.join().unwrap()["params"]["follow"], follow);
    }
}

#[test]
fn history_after_asks_for_what_follows_an_id() {
    let e = env();
    let server = serve(&e.root, vec![result(json!({"end": true}))], true);
    let out = atm(
        &e,
        &[
            "history", "--json", "--after", "m17", "--", "@ada", "helper",
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        server.join().unwrap()["params"],
        json!({"with": ["@ada", "helper"], "last": null, "after": "m17", "follow": false})
    );

    // The two ask for different things, and an id must be one.
    for args in [
        &["history", "--after", "m17", "--last", "5"][..],
        &["history", "--after", "17"][..],
    ] {
        let out = atm(&e, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

/// One `status` reply line with one agent working in `dir`.
fn status_reply(dir: &str) -> Value {
    result(json!({"agents": [{
        "id": "reviewer", "harness": "claude", "model": "opus", "dir": dir,
        "work": {"state": "working", "since": 5, "step": "Edit a.rs", "message": null, "from": null},
        "context": 38, "interrupt": true, "hold": null, "blocked": ["m4"], "unseen": 1
    }]}))
}

#[test]
fn status_prints_the_line_or_json() {
    let e = env();
    let server = serve_once(&e.root, status_reply("/w/shop"));
    let out = atm(&e, &["status"]);
    assert_eq!(text(&out.stdout), "◐ 1 working  ● 1 blocked on you\n");
    assert_eq!(server.join().unwrap()["params"], json!({"follow": false}));

    std::fs::remove_file(Paths::at(&e.root).socket()).unwrap();
    let server = serve_once(&e.root, status_reply("/w/shop"));
    let out = atm(&e, &["status", "--json"]);
    let back: Value = serde_json::from_str(text(&out.stdout).trim_end()).unwrap();
    assert_eq!(back["agents"][0]["dir"], "/w/shop");
    assert_eq!(back["agents"][0]["work"]["step"], "Edit a.rs");
    server.join().unwrap();
}

#[test]
fn status_follow_json_prints_each_snapshot() {
    let e = env();
    let server = serve(
        &e.root,
        vec![status_reply("/w/a"), status_reply("/w/b")],
        false,
    );
    let out = atm(&e, &["status", "--json", "--follow"]);
    let dirs: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["agents"][0]["dir"].clone())
        .collect();
    assert_eq!(dirs, [json!("/w/a"), json!("/w/b")]);
    assert_eq!(server.join().unwrap()["params"], json!({"follow": true}));
}

#[test]
fn chat_name_runs_atm_chat_name_from_path() {
    let e = env();
    let bin = e.work.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join("atm-chat-hello");
    support::write_executable(
        &program,
        b"#!/bin/sh\necho \"hello $1 from $ATM_CORE_HOME\"\n",
        0o755,
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let person = || vec![result(json!({"kind": "person", "address": "@ana"}))];
    let server = serve_each(&e.root, vec![person(), person()]);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_atm"))
            .args(args)
            .env("ATM_CORE_HOME", &e.root)
            .env("PATH", &path)
            .env_remove("ATM_SOCKET")
            .output()
            .unwrap()
    };
    let out = run(&["chat", "hello", "world"]);
    assert_eq!(
        text(&out.stdout),
        format!("hello world from {}\n", e.root.display()),
        "run with this environment, unchanged"
    );
    assert!(out.status.success());

    let out = run(&["chat", "nothere"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("no program atm-chat-nothere on PATH"));
    server.join().unwrap();
}

#[test]
fn chat_new_prints_a_refusal_and_exits_without_drawing() {
    let e = env();
    let server = serve_each(
        &e.root,
        vec![
            vec![result(json!({"kind": "person", "address": "@ana"}))],
            vec![result(json!({"agents": [{
                "id": "quick-1", "harness": "claude", "work": {"state": "idle"}, "interrupt": true
            }]}))],
            vec![json!({"id": "1", "error": {"code": "not_found", "message": "no seat"}})],
            vec![result(json!({"end": true}))],
            vec![json!({"id": "1", "error": {"code": "refused", "message": "seat refused"}})],
        ],
    );
    let out = Command::new(env!("CARGO_BIN_EXE_atm"))
        .args(["chat", "new"])
        .env_clear()
        .env("HOME", &e.work)
        .env("ATM_CORE_HOME", &e.root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "atm: seat refused\n");
    assert!(out.stdout.is_empty());
    let requests = server.join().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|r| r["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["me", "status", "seat.show", "history", "seat.new"],
    );
    assert_eq!(requests[2]["params"]["name"], "quick-2");
    assert_eq!(requests[4]["params"]["name"], "quick-2");
    assert!(!e.work.join("atm-quick/quick-2").exists());
}

#[test]
fn trace_reads_further_back_and_prints_a_steps_result() {
    let e = env();
    let mut lines = a_turn();
    lines.push(result(json!({"end": true})));
    let body =
        |truncated| result(json!({"step": 7, "body": "fn main() {}\n", "truncated": truncated}));
    let server = serve_each(
        &e.root,
        vec![
            lines,
            vec![body(false)],
            vec![body(true)],
            vec![body(false)],
        ],
    );
    let out = atm_utc(&e, &["trace", "chief", "--before", "3"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).starts_with("turn 2  12:00"));
    assert_eq!(
        text(&atm(&e, &["trace", "chief", "--step", "7"]).stdout),
        "fn main() {}\n"
    );
    assert_eq!(
        text(&atm(&e, &["trace", "chief", "--step", "7"]).stdout),
        "fn main() {}\n(cut short: atmd sends at most 64 KiB of a result)\n"
    );
    assert_eq!(
        text(&atm(&e, &["trace", "chief", "--step", "7", "--json"]).stdout),
        "{\"step\":7,\"body\":\"fn main() {}\\n\",\"truncated\":false}\n"
    );
    let sent = server.join().unwrap();
    assert_eq!(
        sent[0]["params"],
        json!({"id": "chief", "follow": false, "turns": 1, "before": 3})
    );
    assert_eq!(sent[1]["method"], "trace.step");
    assert_eq!(sent[1]["params"], json!({"id": "chief", "step": 7}));
    // Reading back does not follow, and a step is read alone.
    for args in [
        &["trace", "chief", "--before", "3", "--follow"][..],
        &["trace", "chief", "--step", "7", "--turns", "2"],
    ] {
        assert!(!atm(&e, args).status.success(), "{args:?}");
    }
}

#[test]
fn every_atm_chat_command_refuses_an_agent() {
    let e = env();
    // On PATH: a pane program of the owner's, which an agent must not reach through atm chat either.
    let bin = e.work.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let hello = bin.join("atm-chat-hello");
    support::write_executable(&hello, b"#!/bin/sh\necho ran\n", 0o755);
    let agent = || vec![result(json!({"kind": "agent", "id": "claude-1"}))];
    let server = serve_each(&e.root, vec![agent(), agent(), agent()]);
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for args in [
        &["chat", "focus", "ask"][..],
        &["chat", "focus", "--follow", "--json"],
        &["chat", "hello"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_atm"))
            .args(args)
            .current_dir(&e.work)
            .env("ATM_CORE_HOME", &e.root)
            .env("PATH", &path)
            .env("TMUX", "/nonexistent,1,0")
            .env("TMUX_PANE", "%0")
            .env_remove("ATM_SOCKET")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert_eq!(
            text(&out.stderr),
            "atm: atm chat is for people; agents use atm send and atm history\n",
            "{args:?}"
        );
        assert!(!text(&out.stdout).contains("ran"), "{args:?}");
    }
    server.join().unwrap();
}
