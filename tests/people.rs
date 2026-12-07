//! Named people through a private atmd and its owner and agent clients.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_core::message::Message;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{sent_time, Atmd, Sandbox};

fn scripted() -> (Sandbox, Atmd) {
    let sb = Sandbox::scripted();
    let daemon = sb.atmd(&[]);
    ok(sb.atm(&["start", "miro", "--harness", "claude"]));
    (sb, daemon)
}

fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn refuses(output: Output, reason: &str) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(reason), "{stderr}");
}

#[test]
fn the_owner_can_manage_people_and_the_list_survives_restart() {
    let sb = Sandbox::new();
    let daemon = sb.atmd(&[]);
    assert!(ok(sb.atm(&["person", "list"])).is_empty());
    let login = atmd::procid::own_login().unwrap();
    refuses(
        sb.atm(&["person", "add", &login, "--reach", "miro"]),
        "owner's login",
    );
    refuses(
        sb.atm(&["person", "add", "@guest", "--reach", "miro"]),
        "invalid id",
    );
    refuses(sb.atm(&["person", "add", "guest"]), "--reach");
    refuses(
        sb.atm(&["person", "add", "guest", "--reach", "@other"]),
        "invalid id",
    );
    assert_eq!(
        ok(sb.atm(&["person", "add", "guest", "--reach", "other", "--reach", "miro"])),
        "@guest may reach miro, other\n"
    );
    ok(sb.atm(&["person", "add", "guest", "--reach", "other"]));
    ok(sb.atm(&["person", "add", "friend", "--reach", "miro"]));
    let path = sb.paths.root.join("people.json");
    let entries: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        entries,
        json!({"guest": {"reach": ["other"]}, "friend": {"reach": ["miro"]}})
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(daemon);

    let _daemon = sb.atmd(&[]);
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        "@friend may reach miro\n@guest may reach other\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "remove", "guest"])),
        "@guest removed\n"
    );
    refuses(
        sb.atm(&["person", "remove", "guest"]),
        "no listed person '@guest'",
    );
    assert_eq!(ok(sb.atm(&["person", "list"])), "@friend may reach miro\n");
}

#[test]
fn time_zones_can_be_set_and_cleared_after_loading_an_old_people_file() {
    let sb = Sandbox::new();
    let path = sb.paths.root.join("people.json");
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(&path, r#"{"guest": ["miro"]}"#).unwrap();
    let daemon = sb.atmd(&[]);
    assert_eq!(ok(sb.atm(&["person", "list"])), "@guest may reach miro\n");
    refuses(
        sb.atm(&[
            "person",
            "add",
            "guest",
            "--reach",
            "other",
            "--tz",
            "Not/AZone",
        ]),
        "unknown time zone 'Not/AZone'",
    );
    assert_eq!(ok(sb.atm(&["person", "list"])), "@guest may reach miro\n");
    assert_eq!(
        ok(sb.atm(&["person", "tz", "guest", "Asia/Kolkata"])),
        "@guest may reach miro; time zone Asia/Kolkata\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "add", "guest", "--reach", "other"])),
        "@guest may reach other; time zone Asia/Kolkata\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "tz", "guest", "Pacific/Auckland"])),
        "@guest may reach other; time zone Pacific/Auckland\n"
    );
    refuses(
        sb.atm(&["person", "tz", "guest", "Etc/Unknown"]),
        "unknown time zone 'Etc/Unknown'",
    );
    refuses(sb.atm(&["person", "tz", "guest"]), "<ZONE>");
    refuses(
        sb.atm(&["person", "tz", "guest", "UTC", "--clear"]),
        "cannot be used with",
    );
    refuses(
        sb.atm(&["person", "tz", "friend", "UTC"]),
        "no listed person '@friend'",
    );
    drop(daemon);

    let _daemon = sb.atmd(&[]);
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        "@guest may reach other; time zone Pacific/Auckland\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "tz", "guest", "--clear"])),
        "@guest may reach other\n"
    );
    assert_eq!(ok(sb.atm(&["person", "list"])), "@guest may reach other\n");
    let entries: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(entries, json!({"guest": {"reach": ["other"]}}));
}

#[test]
fn bad_stored_time_zones_are_logged_without_losing_people() {
    let sb = Sandbox::new();
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(
        sb.paths.root.join("people.json"),
        r#"{
            "friend": {"reach": ["other"], "tz": "Asia/Kolkata"},
            "guest": {"reach": ["miro"], "tz": "Not/AZone\n"},
            "visitor": {"reach": ["miro"], "tz": 42}
        }"#,
    )
    .unwrap();
    let mut daemon = sb.atmd(&[]);
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        "@friend may reach other; time zone Asia/Kolkata\n@guest may reach miro\n@visitor may reach miro\n"
    );
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let stderr = daemon.stderr();
    let warnings: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("ignoring time zone"))
        .collect();
    assert_eq!(
        warnings,
        [
            r"atmd: ignoring time zone for @guest: unknown time zone 'Not/AZone\n'",
            "atmd: ignoring time zone for @visitor: expected an IANA time zone name",
        ]
    );
}

#[test]
fn an_agent_cannot_manage_people() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "miro",
        concat!(
            "run $ATM person add intruder --reach miro 2>&1 ; ",
            "run $ATM person assistant guest miro 2>&1 ; ",
            "run $ATM person remove guest 2>&1 ; say done",
        ),
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 3, "{ran:?}");
    for result in ran {
        assert!(
            result.contains(" -> 1: atm: only the owner can manage people"),
            "{result}"
        );
    }
    assert_eq!(ok(sb.atm(&["person", "list"])), "@guest may reach miro\n");
}

#[test]
fn agents_can_list_only_the_people_they_assist_without_reach() {
    let (sb, _daemon) = scripted();
    let login = atmd::procid::own_login().unwrap();
    ok(sb.atm(&["seat", "new", "helper", "--harness", "claude", "--dir", "."]));
    ok(sb.atm(&["start", "--seat", "helper"]));
    ok(sb.atm(&["start", "other", "--harness", "claude"]));
    ok(sb.atm(&[
        "person",
        "add",
        "guest",
        "--reach",
        "other",
        "--assistant",
        "helper",
        "--tz",
        "Asia/Kolkata",
    ]));
    ok(sb.atm(&[
        "person",
        "add",
        "friend",
        "--reach",
        "helper",
        "--assistant",
        "miro",
    ]));
    ok(sb.atm(&["person", "add", "visitor", "--reach", "miro"]));
    ok(sb.atm(&["person", "assistant", &login, "helper"]));
    ok(sb.atm(&["person", "tz", &login, "UTC"]));

    let mut full = [
        format!("@{login} (owner); assistant helper; time zone UTC\n"),
        "@friend may reach helper; assistant miro\n".into(),
        "@guest may reach other; assistant helper; time zone Asia/Kolkata\n".into(),
        "@visitor may reach miro\n".into(),
    ];
    full.sort_unstable();
    assert_eq!(ok(sb.atm(&["person", "list"])), full.concat());

    let mut assigned = [
        format!("@{login}; assistant helper; time zone UTC\n"),
        "@guest; assistant helper; time zone Asia/Kolkata\n".into(),
    ];
    assigned.sort_unstable_by(|a, b| a.split(';').next().cmp(&b.split(';').next()));
    for (agent, expected) in [
        ("helper", assigned.concat()),
        ("miro", "@friend; assistant miro\n".into()),
        ("other", String::new()),
    ] {
        ok(sb.atm(&[
            "send",
            "--wait",
            agent,
            "run $ATM person list > people-list 2>&1 ; say done",
        ]));
        assert_eq!(
            fs::read_to_string(sb.dir.path().join("people-list")).unwrap(),
            expected
        );
        assert!(sb.logged("ran").last().unwrap().ends_with(" -> 0: "));
    }
}

#[test]
fn only_the_named_assistant_and_the_owner_can_change_a_persons_zone() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["start", "other", "--harness", "claude"]));
    assert_eq!(
        ok(sb.atm(&[
            "person",
            "add",
            "guest",
            "--reach",
            "miro",
            "--assistant",
            "miro"
        ])),
        "@guest may reach miro; assistant miro\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "add", "guest", "--reach", "other"])),
        "@guest may reach other; assistant miro\n"
    );
    refuses(sb.atm(&["person", "assistant", "guest"]), "<AGENT>");
    refuses(
        sb.atm(&["person", "assistant", "guest", "miro", "--clear"]),
        "cannot be used with",
    );

    let set_zone = "run $ATM person tz guest Asia/Kolkata 2>&1 ; say done";
    ok(sb.atm(&["send", "--wait", "miro", set_zone]));
    ok(sb.atm(&["send", "--wait", "other", set_zone]));
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        "@guest may reach other; assistant miro; time zone Asia/Kolkata\n"
    );
    assert_eq!(
        ok(sb.atm(&["person", "assistant", "guest", "--clear"])),
        "@guest may reach other; time zone Asia/Kolkata\n"
    );
    ok(sb.atm(&["send", "--wait", "miro", set_zone]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 3, "{ran:?}");
    assert!(
        ran[0].ends_with(" -> 0: @guest may reach other; assistant miro; time zone Asia/Kolkata"),
        "{ran:?}"
    );
    for result in &ran[1..] {
        assert!(
            result.ends_with(
                " -> 1: atm: only the owner or guest's assistant can set guest's time zone"
            ),
            "{result}"
        );
    }
    assert_eq!(
        ok(sb.atm(&["person", "tz", "guest", "UTC"])),
        "@guest may reach other; time zone UTC\n"
    );
}

#[test]
fn the_owners_zone_is_shown_in_headers_and_can_be_changed_by_their_assistant() {
    let sb = Sandbox::scripted();
    let daemon = sb.atmd(&[("TZ", "UTC")]);
    let login = atmd::procid::own_login().unwrap();
    let owner = format!("@{login}");
    assert_eq!(
        ok(sb.atm(&["person", "tz", &login, "Asia/Kolkata"])),
        format!("{owner} (owner); time zone Asia/Kolkata\n")
    );
    ok(sb.atm(&["person", "assistant", &login, "helper"]));
    let path = sb.paths.root.join("people.json");
    let entries: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        entries,
        json!({(login.clone()): {"assistant": "helper", "tz": "Asia/Kolkata"}})
    );
    drop(daemon);

    let _daemon = sb.atmd(&[("TZ", "UTC")]);
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        format!("{owner} (owner); assistant helper; time zone Asia/Kolkata\n")
    );
    ok(sb.atm(&["start", "other", "--harness", "claude"]));
    refuses(
        sb.atm(&["send", "--as", &owner, "other", "not a relay"]),
        &format!("no listed person '{owner}'"),
    );
    ok(sb.atm(&[
        "send",
        "--sent-at",
        "1765029900000",
        "--wait",
        "other",
        &format!("run $ATM send {owner} hello ; say done"),
    ]));
    let prompts = sb.logged("text");
    let header = format!("[m1 from {owner}, Sat 6 Dec 14:05, 19:35 in Asia/Kolkata]");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].contains(&header), "{prompts:?}");
    assert!(sb.logged("ran")[0].contains(&format!(" -> 0: m2 sent to {owner}")));

    ok(sb.atm(&["seat", "new", "helper", "--harness", "claude", "--dir", "."]));
    ok(sb.atm(&["start", "--seat", "helper"]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "helper",
        &format!("run $ATM person tz {login} --clear 2>&1 ; say done"),
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(
        ran[1].ends_with(&format!(" -> 0: {owner} (owner); assistant helper")),
        "{ran:?}"
    );
    assert_eq!(
        ok(sb.atm(&["person", "list"])),
        format!("{owner} (owner); assistant helper\n")
    );
    ok(sb.atm(&["person", "assistant", &login, "--clear"]));
    assert!(ok(sb.atm(&["person", "list"])).is_empty());
}

const WAIT: Duration = Duration::from_secs(5);

fn history(sb: &Sandbox) -> Vec<Message> {
    ok(sb.atm(&["history", "--json", "@guest", "miro"]))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_relay_uses_the_original_send_time_but_keeps_arrival_order() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    let sent_times = [86_400_000, 0];
    for (sent_at, body) in sent_times.into_iter().zip(["say first", "say second"]) {
        ok(sb.atm(&[
            "send",
            "--as",
            "@guest",
            "--sent-at",
            &sent_at.to_string(),
            "--wait",
            "miro",
            body,
        ]));
    }
    let messages = history(&sb);
    let prompts = sb.logged("text");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let [first, _, second, _] = messages.as_slice() else {
        panic!("expected two relayed messages and their answers: {messages:?}");
    };
    for (i, (message, id)) in [(first, "m1"), (second, "m3")].into_iter().enumerate() {
        let at = sent_times[i];
        let prompt = &prompts[i];
        assert_eq!(message.id.to_string(), id);
        assert_eq!(message.sent_at, Some(at));
        assert!(message.at > at);
        let header = format!("[{id} from @guest, {}]", sent_time(at));
        assert!(prompt.contains(&header), "{prompt}");
    }
}

#[test]
fn a_listed_persons_zone_is_shown_to_the_agent() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[("TZ", "UTC")]);
    ok(sb.atm(&["start", "miro", "--harness", "claude"]));
    assert_eq!(
        ok(sb.atm(&[
            "person",
            "add",
            "guest",
            "--reach",
            "miro",
            "--tz",
            "Asia/Kolkata"
        ])),
        "@guest may reach miro; time zone Asia/Kolkata\n"
    );
    // 2025-12-06 14:05 UTC, regardless of when the relay reaches atmd.
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "--sent-at",
        "1765029900000",
        "--wait",
        "miro",
        "say hello",
    ]));
    let prompts = sb.logged("text");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(
        prompts[0].contains("[m1 from @guest, Sat 6 Dec 14:05, 19:35 in Asia/Kolkata]"),
        "{prompts:?}"
    );
}

#[test]
fn an_agents_sent_at_is_refused() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "miro",
        "run $ATM send --sent-at 0 @guest backdated 2>&1 ; say done",
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(
        ran[0].contains(" -> 1: atm: only the owner can use --sent-at"),
        "{ran:?}"
    );
    assert!(history(&sb).is_empty());
}

#[test]
fn a_future_sent_at_is_capped_at_arrival() {
    let (sb, _daemon) = scripted();
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
    };
    let before = now();
    ok(sb.atm(&[
        "send",
        "--sent-at",
        &u64::MAX.to_string(),
        "miro",
        "say hello",
    ]));
    let lines = ok(sb.atm(&["history", "--json", "miro"]));
    let sent: Message = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
    assert!((before..=now()).contains(&u128::from(sent.at)));
    assert_eq!(sent.sent_at, Some(sent.at));
}

#[test]
fn the_bridge_can_relay_and_follow_both_kinds_of_reply() {
    let (sb, _daemon) = scripted();
    refuses(
        sb.atm(&["send", "--as", "@guest", "miro", "hello"]),
        "no listed person '@guest'",
    );
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&["person", "add", "friend", "--reach", "miro"]));
    refuses(
        sb.atm(&["send", "--as", "guest", "miro", "hello"]),
        "--as @NAME",
    );
    refuses(
        sb.atm(&["send", "--as", "@guest", "other", "hello"]),
        "@guest may not reach other",
    );
    refuses(
        sb.atm(&["send", "--as", "@guest", "@friend", "hello"]),
        "@guest may not reach @friend",
    );
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "--wait",
        "miro",
        "say first answer",
    ]));

    let mut follower = Atmd {
        child: Command::new(env!("CARGO_BIN_EXE_atm"))
            .args(["history", "@guest", "miro", "--follow", "--json"])
            .env("ATM_CORE_HOME", &sb.paths.root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    };
    let stdout = follower.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx
                .send(serde_json::from_str::<Message>(&line.unwrap()).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    let next = || rx.recv_timeout(WAIT).unwrap();
    let sent = next();
    assert_eq!(sent.from.to_string(), "@guest");
    assert_eq!(sent.to.to_string(), "miro");
    let answer = next();
    assert!(answer.final_text);
    assert_eq!(answer.reply_to, Some(sent.id));
    assert_eq!(answer.body, "first answer");
    assert_eq!(answer.to.to_string(), "@guest");

    let id = answer.id.to_string();
    refuses(
        sb.atm(&[
            "send",
            "--as",
            "@friend",
            "--reply-to",
            &id,
            "not my thread",
        ]),
        "neither sent by you nor to you",
    );
    refuses(
        sb.atm(&["send", "--reply-to", &id, "not my thread"]),
        "neither sent by you nor to you",
    );
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "--reply-to",
        &id,
        "say follow-up answer",
    ]));
    let follow_up = next();
    assert_eq!(follow_up.from.to_string(), "@guest");
    assert_eq!(follow_up.reply_to, Some(answer.id));
    assert_eq!(next().body, "follow-up answer");

    ok(sb.atm(&[
        "send",
        "--wait",
        "miro",
        "run $ATM send @guest hello ; say done",
    ]));
    let direct = next();
    assert_eq!(direct.body, "hello");
    assert_eq!(direct.from.to_string(), "miro");
    assert_eq!(direct.to.to_string(), "@guest");
    assert_eq!(direct.reply_to, None);
    assert!(!direct.final_text);
    drop(follower);
    reader.join().unwrap();
}

#[test]
fn only_the_owner_relays_and_only_a_reachable_agent_can_send_back() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["start", "other", "--harness", "claude"]));
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "other",
        concat!(
            "run $ATM send @guest no 2>&1 ; ",
            "run $ATM send --as @guest miro no 2>&1 ; say done",
        ),
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(
        ran[0].contains(" -> 1: atm: other may not reach @guest"),
        "{ran:?}"
    );
    assert!(
        ran[1].contains(" -> 1: atm: only the owner can use --as"),
        "{ran:?}"
    );
    assert!(history(&sb).is_empty());
}

#[test]
fn replacing_reach_changes_both_sides_of_explicit_sends() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["start", "other", "--harness", "claude"]));
    ok(sb.atm(&[
        "person", "add", "guest", "--reach", "miro", "--reach", "other",
    ]));
    for agent in ["miro", "other"] {
        ok(sb.atm(&["send", "--as", "@guest", "--wait", agent, "say hello"]));
    }
    let reply = history(&sb).pop().unwrap().id.to_string();

    ok(sb.atm(&["person", "add", "guest", "--reach", "other"]));
    refuses(
        sb.atm(&["send", "--as", "@guest", "miro", "no"]),
        "@guest may not reach miro",
    );
    refuses(
        sb.atm(&["send", "--as", "@guest", "--reply-to", &reply, "no"]),
        "@guest may not reach miro",
    );
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "--wait",
        "other",
        "say still allowed",
    ]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "miro",
        "run $ATM send @guest no 2>&1 ; say done",
    ]));
    ok(sb.atm(&[
        "send",
        "--wait",
        "other",
        "run $ATM send @guest yes 2>&1 ; say done",
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(
        ran[0].contains(" -> 1: atm: miro may not reach @guest"),
        "{ran:?}"
    );
    assert!(
        ran[1].contains(" -> 0: ") && ran[1].ends_with("sent to @guest"),
        "{ran:?}"
    );
}

#[test]
fn schedules_can_be_for_the_owner_but_not_a_person_without_an_assistant() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    ok(sb.atm(&["seat", "new", "miro", "--harness", "claude", "--dir", "."]));
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    refuses(
        sb.atm(&[
            "schedule", "add", "miro", "--for", "@guest", "--in", "1h", "reminder",
        ]),
        "miro is not @guest's assistant",
    );
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    ok(sb.atm(&[
        "schedule", "add", "miro", "--for", &owner, "--in", "1h", "reminder",
    ]));
}

#[test]
fn removal_refuses_new_sends_but_keeps_an_in_flight_turns_answer() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "miro",
        "run timeout 5 sh -c 'while test ! -f release; do sleep 0.02; done' ; say late reply",
    ]));
    let deadline = Instant::now() + WAIT;
    while sb.logged("got").is_empty() {
        assert!(
            Instant::now() < deadline,
            "miro did not start the guest's turn"
        );
        thread::sleep(Duration::from_millis(10));
    }
    ok(sb.atm(&["person", "remove", "guest"]));
    fs::write(sb.dir.path().join("release"), "").unwrap();
    refuses(
        sb.atm(&["send", "--as", "@guest", "miro", "later"]),
        "no listed person '@guest'",
    );
    refuses(
        sb.atm(&["send", "--as", "@guest", "--reply-to", "m1", "later"]),
        "no listed person '@guest'",
    );
    ok(sb.atm(&[
        "send",
        "--wait",
        "miro",
        concat!(
            "run $ATM send @guest after 2>&1 ; ",
            "run $ATM send --reply-to m1 after 2>&1 ; say done",
        ),
    ]));
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 3, "{ran:?}");
    assert!(ran[0].ends_with(" -> 0: "), "{ran:?}");
    assert!(
        ran[1..]
            .iter()
            .all(|result| result.contains(" -> 1: atm: no person '@guest'")),
        "{ran:?}"
    );
    let messages = history(&sb);
    let [question, answer] = messages.as_slice() else {
        panic!("expected the question and retained answer, got {messages:?}");
    };
    assert_eq!(question.from.to_string(), "@guest");
    assert_eq!(answer.to.to_string(), "@guest");
    assert!(answer.final_text);
    assert_eq!(answer.reply_to, Some(question.id));
    assert_eq!(answer.body, "late reply");
}

#[test]
fn a_relayed_slash_command_is_ordinary_message_text() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&["send", "--as", "@guest", "--wait", "miro", "/clear"]));
    let prompts = sb.logged("text");
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    let messages = history(&sb);
    let header = format!("[m1 from @guest, {}]", sent_time(messages[0].at));
    assert!(prompts[0].contains(&header), "{prompts:?}");
    assert!(prompts[0].ends_with("> /clear"), "{prompts:?}");
    assert_eq!(messages[0].body, "/clear");
}

#[test]
fn chat_talk_shows_the_owners_agent_conversation_not_a_listed_persons() {
    let (sb, _daemon) = scripted();
    ok(sb.atm(&["person", "add", "guest", "--reach", "miro"]));
    ok(sb.atm(&[
        "send",
        "--as",
        "@guest",
        "--wait",
        "miro",
        "say for the guest",
    ]));
    ok(sb.atm(&["send", "--wait", "miro", "say for the owner"]));
    let talk_history = ok(sb.atm(&["history", "miro"]));
    assert!(talk_history.contains("for the owner"));
    assert!(!talk_history.contains("for the guest"));
    assert_eq!(history(&sb)[1].body, "for the guest");
    refuses(
        sb.atm(&["chat", "talk", "@guest"]),
        "atm chat takes an agent ID",
    );
}
