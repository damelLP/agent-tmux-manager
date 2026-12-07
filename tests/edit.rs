//! Message edits through a private daemon and scripted harness.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::{self, CallError};
use atm_core::message::Message;
use atm_protocol::{code, Sent, WireError};
use serde_json::{json, Value};
use std::fs;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};
use support::Sandbox;

const WAIT: Duration = Duration::from_secs(10);

fn desk() -> (Sandbox, support::Atmd) {
    let sb = Sandbox::scripted();
    let daemon = sb.atmd(&[]);
    sb.call("start", json!({"id": "worker", "dir": sb.dir.path()}))
        .unwrap();
    (sb, daemon)
}

fn send(sb: &Sandbox, params: Value) -> Sent {
    serde_json::from_value(sb.call("send", params).unwrap()).unwrap()
}

fn refusal(result: Result<Value, CallError>) -> WireError {
    match result {
        Err(CallError::Daemon(error)) => error,
        other => panic!("expected a daemon refusal, got {other:?}"),
    }
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn hold(sb: &Sandbox, gate: &str, quiet: bool) -> Sent {
    let quiet = if quiet { "run $ATM quiet 1h ; " } else { "" };
    let held = send(
        sb,
        json!({"to": "worker", "body": format!(
            "{quiet}run timeout 15s sh -c 'touch {gate}.entered && until test -f {gate}.release; do sleep 0.01; done' ; say ready"
        )}),
    );
    until(gate, || {
        sb.dir.path().join(format!("{gate}.entered")).is_file()
    });
    held
}

fn release(sb: &Sandbox, gate: &str) {
    fs::write(sb.dir.path().join(format!("{gate}.release")), "").unwrap();
}

fn history(sb: &Sandbox) -> Vec<Message> {
    let out = sb.atm(&["history", "--json", "worker"]);
    assert!(out.status.success(), "{:?}", out);
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn replacement_keeps_the_slot_recipient_reply_and_urgency_and_answers_the_old_waiter() {
    let (sb, _daemon) = desk();
    let held = hold(&sb, "hold", true);
    let original = client::open(
        &sb.paths.socket(),
        "send",
        json!({"reply_to": held.id, "body": "say superseded", "wait": true, "blocker": true}),
        WAIT,
    )
    .unwrap();
    let mut original = original;
    let old: Sent = serde_json::from_value(original.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let later = send(
        &sb,
        json!({"to": "worker", "body": "say queued-later", "blocker": true}),
    );
    let new = send(
        &sb,
        json!({"edits": old.id, "body": "say revised", "sent_at": 1}),
    );
    assert_eq!(new.to, "worker");
    assert!(!new.waiting);
    assert!(new.id > later.id);

    let messages = history(&sb);
    let original_text = messages.iter().find(|m| m.id == old.id).unwrap();
    assert!(original_text.withdrawn);
    assert_eq!(original_text.body, "say superseded");
    let replacement = messages.iter().find(|m| m.id == new.id).unwrap();
    assert_eq!(replacement.edits, Some(old.id));
    assert_eq!(replacement.from, original_text.from);
    assert_eq!(replacement.to, original_text.to);
    assert_eq!(replacement.reply_to, Some(held.id));
    assert_eq!(replacement.sent_at, Some(1));
    assert!(replacement.blocker && !replacement.withdrawn);

    release(&sb, "hold");
    let answer = original.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(answer["reply"]["reply_to"], json!(new.id));
    assert_eq!(answer["reply"]["body"], "revised");
    until("later delivery", || {
        sb.logged("got")
            .iter()
            .any(|line| line.contains(&later.id.to_string()))
    });
    let got = sb.logged("got");
    let position = |id: &str| {
        got.iter()
            .position(|line| line.starts_with(&format!("[{id} ")))
    };
    assert!(position(&old.id.to_string()).is_none(), "{got:?}");
    assert!(
        position(&new.id.to_string()).unwrap() < position(&later.id.to_string()).unwrap(),
        "{got:?}"
    );
}

#[test]
fn refusal_reasons_name_the_problem_without_changing_history() {
    let (sb, _daemon) = desk();
    let held = hold(&sb, "refuse", false);
    sb.call("person.add", json!({"name": "guest", "reach": ["worker"]}))
        .unwrap();
    let foreign = sb
        .call(
            "send.as",
            json!({"as": "@guest", "to": "worker", "body": "foreign"}),
        )
        .unwrap();
    let person = send(&sb, json!({"to": "@guest", "body": "person"}));
    let path = sb.dir.path().join("picture.png");
    fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
    let picture = send(
        &sb,
        json!({"to": "worker", "body": "[Image #1]", "images": [{"number": 1, "path": path}]}),
    );
    let before = history(&sb);
    for (id, expected, why) in [
        (
            foreign["id"].as_str().unwrap().to_owned(),
            code::REFUSED,
            "not yours",
        ),
        (person.id.to_string(), code::REFUSED, "not sent to an agent"),
        (
            held.id.to_string(),
            code::ALREADY_TAKEN,
            "already been taken",
        ),
        (picture.id.to_string(), code::REFUSED, "has pictures"),
    ] {
        let error = refusal(sb.call("send", json!({"edits": id, "body": "discard me"})));
        assert_eq!(error.code, expected, "{error:?}");
        assert!(error.message.contains(why), "{error:?}");
    }
    for params in [
        json!({"edits": picture.id, "to": "worker", "body": "both"}),
        json!({"edits": picture.id, "reply_to": held.id, "body": "both"}),
    ] {
        let error = refusal(sb.call("send", params));
        assert_eq!(error.code, code::INVALID_PARAMS, "{error:?}");
    }
    assert_eq!(history(&sb), before);
    release(&sb, "refuse");
}

#[test]
fn racing_a_delivery_either_replaces_the_text_or_refuses_without_appending() {
    let (sb, _daemon) = desk();
    hold(&sb, "race", false);
    let old = send(&sb, json!({"to": "worker", "body": "say race-original"}));
    let start = Barrier::new(2);
    let edited = thread::scope(|scope| {
        let edit = scope.spawn(|| {
            start.wait();
            sb.call(
                "send",
                json!({"edits": old.id, "body": "say race-replacement"}),
            )
        });
        start.wait();
        release(&sb, "race");
        edit.join().unwrap()
    });
    let expected = match edited {
        Ok(value) => {
            let new: Sent = serde_json::from_value(value).unwrap();
            assert!(
                history(&sb)
                    .iter()
                    .find(|m| m.id == old.id)
                    .unwrap()
                    .withdrawn
            );
            new.id
        }
        refused => {
            assert_eq!(refusal(refused).code, code::ALREADY_TAKEN);
            assert!(!history(&sb).iter().any(|m| m.edits == Some(old.id)));
            old.id
        }
    };
    // A following barrier message proves the queue drained, not just that we looked too early.
    send(
        &sb,
        json!({"to": "worker", "body": "say done", "wait": false}),
    );
    until("race and barrier delivery", || {
        sb.logged("text")
            .iter()
            .any(|line| line.contains("> say done"))
    });
    let got = sb.logged("got");
    assert!(
        got.iter()
            .any(|line| line.starts_with(&format!("[{expected} "))),
        "{got:?}"
    );
    let text = sb.logged("text").join("\n");
    assert_eq!(
        text.contains("> say race-original"),
        expected == old.id,
        "{text}"
    );
    assert_eq!(
        text.contains("> say race-replacement"),
        expected != old.id,
        "{text}"
    );
}
