//! The messaging design's thirteen acceptance cases, and the replies design's (`replies_*`), through the real
//! binaries.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_core::message::Message;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{sent_time, Atmd, Sandbox};

const WAIT: Duration = Duration::from_secs(10);

struct Desk {
    daemon: Option<Atmd>,
    sb: Sandbox,
    harness: &'static str,
}

impl Desk {
    fn each(env: &[(&str, &str)], test: impl Fn(Self)) {
        let harnesses = [
            "claude",
            #[cfg(feature = "pi")]
            "pi",
        ];
        for harness in harnesses {
            let sb = Sandbox::scripted();
            let daemon = Some(sb.atmd(env));
            test(Self {
                daemon,
                sb,
                harness,
            });
        }
    }

    fn spawn(&self, args: &[&str]) -> Cli {
        let child = Command::new(atm_exe())
            .args(args)
            .env("ATM_CORE_HOME", &self.sb.paths.root)
            .current_dir(self.sb.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Cli {
            child: Some(child),
            label: format!("{}: atm {args:?}", self.harness),
        }
    }

    fn atm(&self, args: &[&str]) -> String {
        self.spawn(args).success()
    }

    fn start(&self, id: &str) {
        self.atm(&["start", id, "--harness", self.harness]);
    }

    fn entered(&self, gate: &str) {
        until(gate, WAIT, || {
            self.sb.dir.path().join(format!("{gate}.entered")).exists()
        });
    }

    fn release(&self, gate: &str) {
        fs::write(self.sb.dir.path().join(format!("{gate}.release")), "").unwrap();
    }

    fn stored(&self) -> Vec<Message> {
        json_lines(&self.sb.paths.log())
    }

    fn await_send(&self, id: &str) {
        until(id, WAIT, || {
            self.stored().iter().any(|m| m.id == id.parse().unwrap())
        });
    }

    fn sent_time(&self, id: &str) -> String {
        sent_time(message(&self.stored(), id).at)
    }

    fn reply(&self, id: &str, from: &str, to: &str, body: &str, notice: bool) -> Message {
        let all = self.stored();
        let replies: Vec<_> = all
            .iter()
            .filter(|m| m.reply_to == Some(id.parse().unwrap()))
            .collect();
        assert_eq!(
            replies.len(),
            1,
            "{}: replies to {id}: {all:?}",
            self.harness
        );
        let reply = replies[0];
        assert_eq!(reply.from.to_string(), from);
        assert_eq!(reply.to.to_string(), to);
        assert_eq!(reply.body, body);
        assert_eq!(reply.notice, notice);
        reply.clone()
    }

    // Captured: claude 2.1.334, 2 Dec 2026.
    // Captured: pi 1.6.1, 2 Dec 2026.
    // Both fakes report receipt while a tool is still running.
    fn receipts(&self, agent: &str) -> usize {
        json_lines::<Value>(&self.sb.paths.output(&agent_id(agent)))
            .into_iter()
            .filter(|v| {
                (v["type"] == "command_lifecycle" && v["state"] == "queued")
                    || (v["type"] == "response" && v["command"] == "prompt" && v["success"] == true)
            })
            .count()
    }

    // Captured: claude 2.1.334, 2 Dec 2026.
    // Captured: pi 1.6.1, 2 Dec 2026.
    fn verdicts(&self, agent: &str) -> Vec<String> {
        json_lines::<Value>(&self.sb.paths.output(&agent_id(agent)))
            .into_iter()
            .filter_map(|v| {
                if v["type"] == "result" {
                    v["result"].as_str().map(str::to_owned)
                } else if v["type"] == "turn_end" && v["message"]["stopReason"] == "stop" {
                    v["message"]["content"][0]["text"]
                        .as_str()
                        .map(str::to_owned)
                } else {
                    None
                }
            })
            .collect()
    }

    fn ran(&self, command: &str, stdout: &str) {
        let log = fs::read_to_string(&self.sb.log).unwrap();
        assert!(
            log.contains(&format!("ran: {command} -> 0: {stdout}\n")),
            "{log}"
        );
    }
}

struct Cli {
    child: Option<Child>,
    label: String,
}

impl Cli {
    fn output(mut self) -> Output {
        until(&self.label, WAIT, || {
            self.child.as_mut().unwrap().try_wait().unwrap().is_some()
        });
        self.child.take().unwrap().wait_with_output().unwrap()
    }

    fn success(self) -> String {
        let label = self.label.clone();
        let output = self.output();
        assert!(output.status.success(), "{label}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn atm_exe() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm")
}

fn person() -> String {
    let output = Command::new("id").arg("-un").output().unwrap();
    assert!(output.status.success());
    format!("@{}", String::from_utf8(output.stdout).unwrap().trim())
}

fn until(what: &str, wait: Duration, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + wait;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn json_lines<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    // A file being written can end in a partial line. Ignore only that line.
    match fs::read_to_string(path) {
        Ok(text) => text
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

// A tool call that holds a turn open until the test releases it, without relying
// on how quickly `atm send` is scheduled. Bound it even if the test panics.
fn hold(gate: &str) -> String {
    format!("run timeout 15s sh -c 'touch {gate}.entered && until test -f {gate}.release; do sleep 0.01; done'")
}

#[test]
fn seat_switches_login_and_retries_the_same_message_before_the_queue() {
    rollover_case(Case::Switch);
}

#[test]
fn model_limit_retries_only_the_refused_seat_and_guides_fresh_starts() {
    const LIMITED: &str = "claude-opus-test";
    let sb = Sandbox::scripted();
    let logins = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let [a, b] = ["A", "B"].map(|name| logins.path().join(name));
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
    }
    support::write_executable(
        &sb.dir.path().join("bin/claude"),
        include_bytes!("bin/limited-claude"),
        0o755,
    );
    let d = Desk {
        daemon: Some(sb.atmd(&[("FAKE_LIMIT_MODEL", LIMITED), ("FAKE_ALIAS_MODEL", LIMITED)])),
        sb,
        harness: "claude",
    };
    let registry = atmd::registry::Registry::new(d.sb.paths.clone());
    let record = |name| registry.get(&agent_id(name)).unwrap().unwrap();
    for (name, model) in [("chief", LIMITED), ("other", "claude-other-test")] {
        d.sb.call(
            "seat.new",
            serde_json::json!({
                "name":name,"dir":d.sb.dir.path(),"model":model,"sandbox":{"logins":[a,b]}
            }),
        )
        .unwrap();
        // Start chief with an alias; the refusal names the alias but system/init names the full ID.
        // The fresh start below uses that full ID from the seat file and must skip A.
        if name == "chief" {
            d.atm(&["start", "--seat", name, "--model", "test-alias"]);
        } else {
            d.atm(&["start", "--seat", name]);
        }
        assert_eq!(record(name).grants.active_login.as_ref(), Some(&a));
    }
    let chief = record("chief").launcher;
    let other = record("other").launcher;
    let first = d.spawn(&["send", "chief", "--wait", "original"]);
    d.entered("wait");
    d.release("wait");
    assert_eq!(first.success(), "m1 sent to chief\nchief: B: original\n");
    d.reply("m1", "chief", &person(), "B: original", false);
    assert_eq!(record("chief").grants.active_login.as_ref(), Some(&b));
    assert_ne!(record("chief").launcher, chief);
    assert!(d
        .atm(&["send", "other", "--wait", "next"])
        .ends_with("other: A: next\n"));
    assert_eq!(record("other").launcher, other);
    assert_eq!(
        d.sb.logged("served"),
        ["A > original", "B > original", "A > next"]
    );

    for (name, login) in [("chief", &b), ("other", &a)] {
        d.atm(&["stop", name]);
        d.atm(&["start", "--seat", name]);
        assert_eq!(record(name).grants.active_login.as_ref(), Some(login));
        d.atm(&["stop", name]);
    }
}

#[test]
fn rollover_recovers_a_target_launched_before_registry_commit() {
    rollover_case(Case::Crash);
}

#[test]
fn one_out_login_waits_for_reset_then_answers_on_the_same_process() {
    rollover_case(Case::Wait);
}

#[test]
fn one_login_out_for_a_model_waits_for_reset_then_retries() {
    rollover_case(Case::ModelWait);
}

#[test]
fn source_exiting_at_limit_keeps_the_waiter() {
    rollover_case(Case::Exit);
}

#[test]
fn unusable_replacement_is_skipped_without_a_global_limit_mark() {
    rollover_case(Case::Skip);
}

#[derive(PartialEq, Eq)]
enum Case {
    Switch,
    Skip,
    Crash,
    Wait,
    ModelWait,
    Exit,
}

fn rollover_case(case: Case) {
    let waits_for_reset = matches!(case, Case::Wait | Case::ModelWait);
    let sb = Sandbox::scripted();
    let logins = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let [a, b] = ["A", "B"].map(|s| logins.path().join(s));
    for p in [&a, &b] {
        fs::create_dir(p).unwrap();
    }
    // Synthetic Claude terminal plan refusal on A; record exactly what each generation receives.
    support::write_executable(
        &sb.dir.path().join("bin/claude"),
        include_bytes!("bin/limited-claude"),
        0o755,
    );
    let unusable = logins.path().join("unusable");
    let dirs = if case == Case::Skip {
        fs::create_dir(&unusable).unwrap();
        vec![&a, &unusable, &b]
    } else if waits_for_reset {
        fs::write(sb.dir.path().join("short-reset"), "").unwrap();
        vec![&a]
    } else {
        vec![&a, &b]
    };
    if case == Case::Exit {
        fs::write(sb.dir.path().join("exit-on-limit"), "").unwrap();
    }
    // A stand-in launcher passes descriptors and the spec through. Hold its report, not the
    // new process, so a test daemon can die precisely in the launch-to-registry gap.
    let bin = logins.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = bin.join("atmd");
    fs::hard_link(env!("CARGO_BIN_EXE_atmd"), &exe).unwrap();
    std::os::unix::fs::symlink(atm_exe(), bin.join("atm")).unwrap();
    let launcher = bin.join("atm-launcher");
    let report = sb.dir.path().join("held-report");
    support::write_executable(
        &launcher,
        format!(
            r#"#!/bin/sh
parent=$PPID
report='{report}'
r=$("{real}")
if test -f '{cut}' && ! test -e "$report"; then
    printf '%s' "$r" > "$report.tmp" && mv "$report.tmp" "$report"
    while kill -0 "$parent" 2>/dev/null; do sleep .02; done
    exit 0
fi
printf '%s\n' "$r"
"#,
            real = env!("CARGO_BIN_EXE_atm-launcher"),
            cut = sb.dir.path().join("cut").display(),
            report = report.display()
        )
        .as_bytes(),
        0o700,
    );
    let env: &[(&str, &str)] = if case == Case::ModelWait {
        &[
            ("FAKE_LIMIT_MODEL", "test-model"),
            ("FAKE_LIMIT_NO_INIT", "1"),
        ]
    } else {
        &[]
    };
    let daemon = Some(sb.atmd_from(&exe, env));
    let mut d = Desk {
        daemon,
        sb,
        harness: "claude",
    };
    d.sb.call(
        "seat.new",
        serde_json::json!({"name":"chief","dir":d.sb.dir.path(),"sandbox":{"logins":dirs}}),
    )
    .unwrap();
    fs::write(
        d.sb.paths
            .seat_notes(&"chief".parse().unwrap())
            .join("handover.md"),
        "existing test note",
    )
    .unwrap();
    let soul_path = d.sb.paths.seat_soul(&"chief".parse().unwrap());
    let got_soul = |pid, soul: &str| {
        let bytes = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let argv: Vec<_> = bytes.split(|&byte| byte == 0).collect();
        argv.windows(2)
            .any(|pair| pair == [b"--append-system-prompt".as_slice(), soul.as_bytes()])
    };
    if case == Case::Switch {
        // Real transcript rate_limit_info in the stand-in's synthetic stream envelope.
        fs::write(
            d.sb.dir.path().join("limit-info.json"),
            include_bytes!("fixtures/claude-weekly-overage-exhausted.json"),
        )
        .unwrap();
        fs::write(&soul_path, "first soul").unwrap();
        d.sb.call(
            "seat.new",
            serde_json::json!({"name":"idle","dir":d.sb.dir.path(),"sandbox":{"logins":dirs}}),
        )
        .unwrap();
        d.atm(&["start", "--seat", "idle"]);
    }
    d.atm(&[
        "start",
        "--seat",
        "chief",
        "--model",
        "test-model",
        "--effort",
        "high",
        "--wrapper",
        "/usr/bin/env",
        "--",
        "--fixture",
    ]);
    let source = atmd::registry::Registry::new(d.sb.paths.clone())
        .get(&agent_id("chief"))
        .unwrap()
        .unwrap();
    if case == Case::Switch {
        assert!(got_soul(source.agent.pid, "first soul"));
        fs::write(&soul_path, "replacement soul").unwrap();
    }
    let first = d.spawn(&["send", "chief", "--wait", "original"]);
    d.entered("wait");
    d.atm(&["send", "chief", "queued"]);
    if case == Case::Crash {
        fs::write(d.sb.dir.path().join("cut"), "").unwrap();
    }
    d.release("wait");
    if waits_for_reset {
        let marks_file = d.sb.paths.root.join("login-limits.json");
        until("A marked out", WAIT, || marks_file.exists());
        if case == Case::ModelWait {
            let marks: Value = serde_json::from_slice(&fs::read(marks_file).unwrap()).unwrap();
            let a_marks = &marks[a.to_str().unwrap()];
            assert!(a_marks["account"].is_null());
            assert!(
                a_marks["models"]["test-model"]["until"].is_u64(),
                "without an init or refusal model, use the configured model"
            );
        }
        assert_eq!(d.sb.logged("served"), ["A > original"]);
        assert_eq!(first.success(), "m1 sent to chief\nchief: A: original\n");
        until("queued reply", WAIT, || {
            d.stored().iter().any(|m| m.body == "A: queued")
        });
        assert_eq!(
            d.sb.logged("served"),
            ["A > original", "A > original", "A > queued"]
        );
        assert!(support::alive(source.launcher.pid));
        d.atm(&["stop", "chief"]);
        return;
    }
    if case == Case::Crash {
        until("new launcher report", WAIT, || report.exists());
        let info: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
        let orphan = info["started"]["launcher"]["pid"].as_u64().unwrap() as u32;
        // In the process gap the seat still accepts an urgent message. It must
        // follow the unanswered starter but precede ordinary queued work.
        d.atm(&["send", "chief", "--blocker", "--no-wait", "urgent"]);
        drop(d.daemon.take());
        drop(first);
        d.daemon = Some(d.sb.atmd_from(&exe, &[]));
        assert!(
            support::gone_within(orphan, WAIT),
            "unregistered target still running"
        );
    } else {
        assert_eq!(first.success(), "m1 sent to chief\nchief: B: original\n");
    }
    until("queued reply", WAIT, || {
        d.stored().iter().any(|m| m.body == "B: queued")
    });
    d.reply("m1", "chief", &person(), "B: original", false);
    let mut expected = vec!["A > original", "B > original"];
    if case == Case::Crash {
        expected.push("B > urgent");
    }
    expected.push("B > queued");
    assert_eq!(d.sb.logged("served"), expected);
    assert_eq!(d.sb.logged("brief"), ["True True"]);
    let target = atmd::registry::Registry::new(d.sb.paths.clone())
        .get(&agent_id("chief"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            &source.harness,
            &source.model,
            &source.effort,
            &source.wrapper,
            &source.args,
            &source.dir
        ),
        (
            &target.harness,
            &target.model,
            &target.effort,
            &target.wrapper,
            &target.args,
            &target.dir
        )
    );
    if case == Case::Switch {
        assert!(got_soul(target.agent.pid, "replacement soul"));
        assert!(!got_soul(target.agent.pid, "first soul"));
    }
    assert!(support::gone_within(source.launcher.pid, WAIT));
    d.atm(&["stop", "chief"]);
    if case == Case::Skip {
        assert_eq!(d.sb.logged("launched"), ["A", "unusable", "B"]);
        let marks: Value =
            serde_json::from_slice(&fs::read(d.sb.paths.root.join("login-limits.json")).unwrap())
                .unwrap();
        assert!(marks.get(unusable.to_str().unwrap()).is_none());
        return;
    }
    if case == Case::Switch {
        assert!(d
            .atm(&["send", "idle", "--wait", "next"])
            .ends_with("idle: B: next\n"));
        assert!(!d.sb.logged("served").iter().any(|s| s == "A > next"));
        d.atm(&["stop", "idle"]);
    }
    d.atm(&["start", "--seat", "chief"]);
    assert_eq!(
        atmd::registry::Registry::new(d.sb.paths.clone())
            .get(&agent_id("chief"))
            .unwrap()
            .unwrap()
            .grants
            .custom_auth_dir,
        Some(b)
    );
    d.atm(&["stop", "chief"]);
}

#[test]
fn done_1_send_wait_prints_the_verdict() {
    Desk::each(&[], |d| {
        d.start("a");
        assert_eq!(
            d.atm(&["send", "a", "--wait", "say", "ok"]),
            "m1 sent to a\na: ok\n"
        );
        assert_eq!(
            d.atm(&["history", "a"]),
            format!("m1  {}  say ok\nm2  a  ok  (reply to m1)\n", person())
        );
        assert_eq!(d.receipts("a"), 1);
        assert_eq!(d.verdicts("a"), ["ok"]);
    });
}

#[test]
fn done_2_a_plain_message_waits_its_turn() {
    Desk::each(&[], |d| {
        d.start("a");
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!("{} ; say first", hold("first")),
        ]);
        d.entered("first");
        let second = d.spawn(&["send", "a", "--wait", "say second"]);
        d.await_send("m2");
        // Give the daemon several delivery ticks while the first tool is held.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(d.receipts("a"), 1, "plain message was written mid-turn");
        d.release("first");
        assert_eq!(first.success(), "m1 sent to a\na: first\n");
        assert_eq!(second.success(), "m2 sent to a\na: second\n");
        assert_eq!(d.verdicts("a"), ["first", "second"]);
        d.reply("m2", "a", &person(), "second", false);
    });
}

#[test]
fn done_3_a_blocker_is_slipped_in_and_answered_with_send_reply_to() {
    Desk::each(&[], |d| {
        d.start("a");
        d.atm(&["person", "add", "visitor", "--reach", "a"]);
        // Hold at a second tool gap so "before the turn ends" is an assertion,
        // not a race between the harness and the process printing the answer.
        let work = format!("{} ; {} ; say first", hold("gap"), hold("finish"));
        let first = d.spawn(&["send", "--as", "@visitor", "a", "--wait", &work]);
        d.entered("gap");
        let blocker = d.spawn(&[
            "send",
            "a",
            "--blocker",
            r#"run "$ATM" send --reply-to "$ID" four ; say ignored"#,
        ]);
        // Hold `finish` until the other sender has received their answer.
        until("the blocker to reach the pipe", WAIT, || {
            d.receipts("a") == 2
        });
        d.release("gap");
        assert_eq!(blocker.success(), "m2 sent to a\na: four\n");
        d.entered("finish");
        assert!(d.verdicts("a").is_empty());
        d.release("finish");
        assert_eq!(first.success(), "m1 sent to a\na: ignored\nfirst\n");
        d.reply("m1", "a", "@visitor", "ignored\nfirst", false);
        d.reply("m2", "a", &person(), "four", false);
    });
}

#[test]
fn done_4_quiet_holds_a_blocker() {
    for (timeout, expires) in [("800", true), ("5000", false)] {
        Desk::each(&[("ATM_CORE_BLOCKER_TIMEOUT_MS", timeout)], |d| {
            d.start("a");
            let work = format!(r#"run "$ATM" quiet 1h ; {} ; say first"#, hold("quiet"));
            let first = d.spawn(&["send", "a", "--wait", &work]);
            d.entered("quiet");
            d.ran(
                r#""$ATM" quiet 1h"#,
                "quiet for 1h, or until this turn ends",
            );

            let sent = Instant::now();
            let blocker = d.spawn(&["send", "a", "--blocker", "say side"]);
            d.await_send("m2");
            thread::sleep(Duration::from_millis(200));
            assert_eq!(d.receipts("a"), 1, "blocker was written during quiet");
            if expires {
                until("the expired blocker to reach the pipe", WAIT, || {
                    d.receipts("a") == 2
                });
                assert!(sent.elapsed() >= Duration::from_millis(800));
            }
            d.release("quiet");
            let expected = if expires {
                "m1 sent to a\na: side\nfirst\n"
            } else {
                "m1 sent to a\na: first\n"
            };
            assert_eq!(first.success(), expected);
            let expected = if expires { "side\nfirst" } else { "side" };
            assert_eq!(blocker.success(), format!("m2 sent to a\na: {expected}\n"));

            // Quiet is off in the next turn: a blocker can get into its pipe
            // before the forced-delivery timeout, while the tool is still held.
            let next = d.spawn(&[
                "send",
                "a",
                "--wait",
                &format!("{} ; say next", hold("next")),
            ]);
            d.entered("next");
            let receipts = d.receipts("a");
            let blocker = d.spawn(&["send", "a", "--blocker", "say free"]);
            let early = Duration::from_millis(if expires { 600 } else { 2000 });
            until("the unheld blocker to reach the pipe", early, || {
                d.receipts("a") > receipts
            });
            d.release("next");
            assert!(next.success().ends_with("a: free\nnext\n"));
            assert!(blocker.success().ends_with("a: free\nnext\n"));
        });
    }
}

#[test]
fn done_5_an_agent_asks_another_mid_turn() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        let ask = r#"answer=$("$ATM" send b --blocker say four) && printf '%s\n' "$answer" | grep -x 'b: four'"#;
        let body = format!("run {ask} ; say used four");
        assert_eq!(
            d.atm(&["send", "a", "--wait", &body]),
            "m1 sent to a\na: used four\n"
        );
        d.ran(ask, "b: four");
        assert_eq!(
            d.atm(&["history", "a"]),
            format!(
                "m1  {}  {body}\nm4  a  used four  (reply to m1)\n",
                person()
            )
        );
        assert_eq!(
            d.atm(&["history", "a", "b"]),
            "m2  a  say four\nm3  b  four  (reply to m2)\n"
        );
    });
}

#[test]
fn done_6_the_sender_cannot_be_faked() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        let command = r#"ATM_AGENT=chief USER=root LOGNAME=root "$ATM" send b say x"#;
        d.atm(&["send", "a", "--wait", &format!("run {command} ; say done")]);
        d.ran(command, "m2 sent to b");
        let stored = d.stored();
        assert_eq!(stored[0].from.to_string(), person());
        assert_eq!(stored[1].from.to_string(), "a");
        assert_eq!(stored[1].to.to_string(), "b");
        assert_eq!(stored[1].body, "say x");
    });
}

#[test]
fn done_7_restart_mid_turn() {
    Desk::each(&[], |mut d| {
        d.start("a");
        d.start("b");
        // b sends without waiting. Its reply has to reach its input after restart.
        let start = format!(
            r#"run "$ATM" send a "{}" "; say across restart" ; say sent"#,
            hold("restart")
        );
        assert_eq!(
            d.atm(&["send", "b", "--wait", &start]),
            "m1 sent to b\nb: sent\n"
        );
        d.entered("restart");
        assert_eq!(d.atm(&["send", "a", "say queued"]), "m4 sent to a\n");
        d.daemon = None;
        d.release("restart");
        until("the verdict while atmd is down", WAIT, || {
            d.verdicts("a") == ["across restart"]
        });
        assert_eq!(d.stored().len(), 4);
        d.daemon = Some(d.sb.atmd(&[]));
        until("the recovered reply in b's input", WAIT, || {
            d.sb.logged("got")
                .iter()
                .any(|s| s.contains(" from a, ") && s.contains(", in reply to your m2"))
        });
        until("both replies in history", WAIT, || d.stored().len() >= 6);
        assert_eq!(
            d.atm(&["history", "a"]),
            format!(
                "m4  {}  say queued\nm6  a  queued  (reply to m4)\n",
                person()
            )
        );
        assert_eq!(d.verdicts("a"), ["across restart", "queued"]);
        d.reply("m2", "a", "b", "across restart", false);
        assert_eq!(d.stored().len(), 6);
    });
}

#[test]
fn done_8_no_ping_pong() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        d.atm(&[
            "send",
            "a",
            "--wait",
            r#"run "$ATM" send b say echo back ; say done"#,
        ]);
        until("a to finish the turn started by b's reply", WAIT, || {
            d.verdicts("a").len() >= 2
        });
        assert_eq!(d.verdicts("a"), ["done", "echo: echo back"]);
        thread::sleep(Duration::from_secs(1));
        let all = d.stored();
        assert_eq!(all.len(), 4, "{all:?}");
        d.reply("m2", "b", "a", "echo back", false);
    });
}

#[test]
fn done_9_mutual_blockers_both_return() {
    Desk::each(&[("ATM_CORE_WAIT_LIMIT_MS", "1000")], |d| {
        d.start("a");
        d.start("b");
        // Get both turns to a gate before either starts its blocking command.
        let ask = |from, to| {
            let body = format!(
                r#"{} ; run "$ATM" send {to} --blocker say for {from} ; say {from} done"#,
                hold(from)
            );
            d.spawn(&["send", from, "--wait", &body])
        };
        let a = ask("a", "b");
        let b = ask("b", "a");
        d.entered("a");
        d.entered("b");
        let released = Instant::now();
        d.release("a");
        d.release("b");
        assert!(a.success().ends_with("a: for b\na done\n"));
        assert!(b.success().ends_with("b: for a\nb done\n"));
        assert!(
            released.elapsed() < Duration::from_secs(3),
            "1s waits took {:?}",
            released.elapsed()
        );
        let all = d.stored();
        for (from, to, body) in [("a", "b", "for a"), ("b", "a", "for b")] {
            let ask = all
                .iter()
                .find(|m| {
                    m.from.to_string() == from && m.to.to_string() == to && m.reply_to.is_none()
                })
                .unwrap();
            let output = format!(
                "{id} sent to {to}\nno answer yet to {id}; any later reply will arrive as a message",
                id = ask.id
            );
            d.ran(
                &format!(r#""$ATM" send {to} --blocker say {body}"#),
                &output,
            );
        }
    });
}

#[test]
fn done_10_not_running_is_refused() {
    Desk::each(&[], |d| {
        let output = d.spawn(&["send", "ghost", "say x"]).output();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, b"atm: no agent 'ghost' is running\n");
        assert!(d.stored().is_empty());
    });
}

#[test]
fn done_11_an_ignored_blocker_from_another_sender_gets_its_own_turn() {
    Desk::each(&[], |d| {
        d.start("a");
        d.atm(&["person", "add", "visitor", "--reach", "a"]);
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!("{} ; say first", hold("ignore")),
        ]);
        d.entered("ignore");
        let queued = d.spawn(&["send", "a", "--wait", "say later"]);
        d.await_send("m2");
        let blocker = d.spawn(&["send", "--as", "@visitor", "a", "--blocker", "say side"]);
        until("the blocker to reach the pipe", WAIT, || {
            d.receipts("a") == 2
        });
        d.release("ignore");
        // The fake speaks inline but never runs `atm send --reply-to`; the asker still
        // gets a standalone verdict and its turn precedes the earlier plain send.
        assert_eq!(first.success(), "m1 sent to a\na: side\nfirst\n");
        assert_eq!(blocker.success(), "m3 sent to a\na: side\n");
        assert_eq!(queued.success(), "m2 sent to a\na: later\n");
        assert_eq!(d.verdicts("a"), ["side\nfirst", "side", "later"]);
        d.reply("m3", "a", "@visitor", "side", false);
    });
}

#[test]
fn done_12_stop_tells_senders_and_the_next_run_gets_nothing() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!("{} ; say never", hold("stop")),
        ]);
        d.entered("stop");
        let queued = d.spawn(&["send", "a", "--wait", "say queued"]);
        d.await_send("m2");
        d.atm(&[
            "send",
            "b",
            "--wait",
            r#"run "$ATM" send a say from b ; run "$ATM" send a say more from b ; say sent"#,
        ]);
        d.atm(&["stop", "a"]);
        let summary = "a stopped before answering: m1, m2";
        let notices: Vec<_> = d.stored().into_iter().filter(|m| m.notice).collect();
        assert_eq!(notices.len(), 2, "{notices:?}");
        d.reply("m1", "a", &person(), summary, true);
        for (id, cmd) in [("m1", first), ("m2", queued)] {
            let output = cmd.output();
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(
                output.stdout,
                format!("{id} sent to a\n{summary}\n").as_bytes()
            );
        }
        let notice = d.reply("m4", "a", "b", "a stopped before answering: m4, m5", true);
        let header = format!(
            "[{}, a notice, {}, about your m4",
            notice.id,
            sent_time(notice.at)
        );
        until("b to receive the stop notice", WAIT, || {
            d.sb.logged("got").iter().any(|s| s.starts_with(&header))
        });

        d.start("a");
        assert!(d
            .atm(&["send", "a", "--wait", "say fresh"])
            .ends_with("a: fresh\n"));
        assert_eq!(d.receipts("a"), 1);
        assert_eq!(d.verdicts("a"), ["fresh"]);
    });
}

#[test]
fn done_13_a_fresh_agent_is_told_how_and_can_list() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        d.atm(&[
            "send",
            "a",
            "--wait",
            r#"run "$ATM" list ; run "$ATM" send b --blocker say found b ; say done"#,
        ]);
        d.atm(&["send", "a", "--wait", "say second"]);
        let got = d.sb.logged("got");
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].starts_with("[You are the agent \"a\"."), "{got:?}");
        assert!(
            got[0].contains(atm_exe().to_str().unwrap()) && got[0].contains(" list "),
            "{got:?}"
        );
        assert_eq!(
            got[2],
            format!("[m5 from {}, {}]", person(), d.sent_time("m5"))
        );
        // a lists itself mid-turn: atmd may not have read its turn's start yet (it reads each tick), and its
        // elapsed time is whatever it is.
        let log = fs::read_to_string(&d.sb.log).unwrap();
        assert!(
            log.contains(r#"ran: "$ATM" list -> 0: a  "#) && log.contains("\nb  idle\n"),
            "{log}"
        );
        d.reply("m2", "b", "a", "found b", false);
    });
}

/// One stored message by id.
fn message(all: &[Message], id: &str) -> Message {
    all.iter()
        .find(|m| m.id == id.parse().unwrap())
        .cloned()
        .unwrap()
}

/// b's script as a's shell must write it to pass it on whole: the fake splits a script at " ; ", so b's
/// separators come from printf, and `\$` keeps b's variables for b.
fn passed_on(script: &str) -> String {
    format!(
        "\"{}\"",
        script
            .replace('$', "\\$")
            .replace('"', "\\\"")
            .replace(" ; ", " $(printf '\\073') ")
    )
}

#[test]
fn replies_1_atm_reply_is_gone() {
    Desk::each(&[], |d| {
        let output = d.spawn(&["reply", "m1", "hi"]).output();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("unrecognized subcommand 'reply'"));
    });
}

#[test]
fn replies_3_a_person_follows_up_a_final_text() {
    Desk::each(&[], |d| {
        d.start("a");
        assert_eq!(
            d.atm(&["send", "a", "--wait", "say first"]),
            "m1 sent to a\na: first\n"
        );
        assert_eq!(
            d.atm(&["send", "--reply-to", "m2", "--wait", "say second"]),
            "m3 sent to a\na: second\n"
        );
        let all = d.stored();
        let follow_up = message(&all, "m3");
        assert_eq!(follow_up.reply_to, Some("m2".parse().unwrap()));
        assert!(!follow_up.final_text);
        let back = message(&all, "m4");
        assert_eq!(back.reply_to, Some("m3".parse().unwrap()));
        assert!(back.final_text);
        assert_eq!(d.verdicts("a"), ["first", "second"]);
        assert_eq!(
            d.sb.logged("got").last().unwrap(),
            &format!(
                "[m3 from {}, {}, in reply to your m2]",
                person(),
                sent_time(follow_up.at)
            )
        );
        assert_eq!(
            d.atm(&["history", "a"]),
            format!(
                "m1  {me}  say first\nm2  a  first  (reply to m1)\nm3  {me}  say second  (reply to m2)\n\
                 m4  a  second  (reply to m3)\n",
                me = person()
            )
        );
    });
}

#[test]
fn replies_4_an_agent_follows_up_another_agent() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        // m1 to a; m2 a's question to b, m3 b's final text; m4 a's follow-up, m5 b's final text; m6 a's verdict.
        let ask = r#""$ATM" send b --wait say four"#;
        let follow = r#""$ATM" send --reply-to m3 --wait 'say five'"#;
        let body = format!("run {ask} ; run {follow} ; say done");
        assert_eq!(
            d.atm(&["send", "a", "--wait", &body]),
            "m1 sent to a\na: done\n"
        );
        d.ran(ask, "m2 sent to b\nb: four");
        d.ran(follow, "m4 sent to b\nb: five");
        let all = d.stored();
        assert_eq!(all.len(), 6, "{all:?}");
        let back = message(&all, "m5");
        assert_eq!(
            (back.from.to_string(), back.to.to_string()),
            ("b".into(), "a".into())
        );
        assert_eq!(back.reply_to, Some("m4".parse().unwrap()));
        assert!(back.final_text);
        assert_eq!(d.verdicts("b"), ["four", "five"]);
        assert!(d.sb.logged("got").contains(&format!(
            "[m4 from a, {}, in reply to your m3. What you say at the end of this turn is sent to a. \
             End with just (no reply) if you have nothing new for them.]",
            d.sent_time("m4")
        )));
    });
}

#[test]
fn replies_5_a_final_text_starts_a_turn_that_answers_nobody() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        d.atm(&[
            "send",
            "a",
            "--wait",
            r#"run "$ATM" send b say echo back ; say done"#,
        ]);
        until("a's turn started by b's final text", WAIT, || {
            d.verdicts("a").len() >= 2
        });
        thread::sleep(Duration::from_secs(1));
        let all = d.stored();
        assert_eq!(all.len(), 4, "{all:?}");
        // b's final text and a's verdict race for m3 and m4.
        let back = all
            .iter()
            .find(|m| m.reply_to == Some("m2".parse().unwrap()))
            .unwrap();
        assert!(back.final_text);
        let shown = format!(
            "[{} from b, {}, in reply to your m2. What you say at the end of this turn is sent to nobody",
            back.id,
            sent_time(back.at)
        );
        assert!(d
            .sb
            .logged("got")
            .iter()
            .any(|line| line.starts_with(&shown)));
    });
}

#[test]
fn replies_6_a_late_answer_to_a_blocker_gets_one_turn_back() {
    Desk::each(&[("ATM_CORE_WAIT_LIMIT_MS", "500")], |d| {
        d.start("a");
        d.start("b");
        // b answers a's blocker (m2) after a's wait has given up and a's turn has ended (m3).
        let late = passed_on(r#"work 2000 ; run "$ATM" send --reply-to "$ID" late ; say b done"#);
        let ask = format!(r#""$ATM" send b --blocker {late}"#);
        assert_eq!(
            d.atm(&["send", "a", "--wait", &format!("run {ask} ; say gave up")]),
            "m1 sent to a\na: gave up\n"
        );
        d.ran(
            &ask,
            "m2 sent to b\nno answer yet to m2; any later reply will arrive as a message",
        );
        // m4 b's typed answer starts a turn for a; its final text m5 goes to b; b's turn sends nothing back.
        until("b's turn started by a's final text", WAIT, || {
            d.verdicts("b").len() >= 2
        });
        thread::sleep(Duration::from_secs(1));
        let all = d.stored();
        assert_eq!(all.len(), 5, "{all:?}");
        let answer = message(&all, "m4");
        assert_eq!(answer.reply_to, Some("m2".parse().unwrap()));
        // Urgent at delivery because it answers a blocker; stored as its sender typed it.
        assert!(!answer.blocker && !answer.final_text);
        let back = message(&all, "m5");
        assert_eq!(
            (back.from.to_string(), back.to.to_string()),
            ("a".into(), "b".into())
        );
        assert_eq!(
            (back.reply_to, back.body.as_str()),
            (Some("m4".parse().unwrap()), "echo: late")
        );
        assert!(back.final_text);
        assert_eq!(d.verdicts("b"), ["b done", "echo: echo: late"]);
    });
}

#[test]
fn replies_7_agents_in_a_row_to_a_person_are_capped_and_the_person_starts_the_count_again() {
    Desk::each(&[], |d| {
        d.start("a");
        let me = person();
        // m2 to the person, then m3..m9 each following up the one before: eight agent messages in a row.
        let eight = format!(
            r#""$ATM" send {me} say 1 && for i in 2 3 4 5 6 7 8; do "$ATM" send --reply-to m$i x || exit 1; done"#
        );
        let ninth = r#""$ATM" send --reply-to m9 nine 2>&1 || true"#;
        d.atm(&[
            "send",
            "a",
            "--wait",
            &format!("run {eight} ; run {ninth} ; say done"),
        ]);
        d.ran(ninth, "atm: the thread at m9 already has 8 agent messages in a row; start a new message with \
                       atm send NAME");
        let all = d.stored();
        assert_eq!(all.len(), 10, "{all:?}");
        // A person is never refused, and its message starts the count again.
        assert_eq!(
            d.atm(&["send", "--reply-to", "m9", "--wait", "say again"]),
            "m11 sent to a\na: again\n"
        );
        let after = r#""$ATM" send --reply-to m12 after"#;
        d.atm(&["send", "a", "--wait", &format!("run {after} ; say done")]);
        d.ran(after, &format!("m14 sent to {me}"));
    });
}

#[test]
fn replies_8_a_follow_up_is_not_handed_to_its_senders_wait() {
    Desk::each(&[], |d| {
        d.start("a");
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!("{} ; say first", hold("follow")),
        ]);
        d.entered("follow");
        assert_eq!(
            d.atm(&["send", "--reply-to", "m1", "say also"]),
            "m2 sent to a\n"
        );
        d.release("follow");
        assert_eq!(first.success(), "m1 sent to a\na: first\n");
        until("a's answer to the follow-up", WAIT, || {
            d.stored()
                .iter()
                .any(|m| m.reply_to == Some("m2".parse().unwrap()))
        });
        d.reply("m2", "a", &person(), "also", false);
        assert!(d.sb.logged("got").contains(&format!(
            "[m2 from {}, {}, following up on m1]",
            person(),
            d.sent_time("m2")
        )));
    });
}

#[test]
fn replies_9_reply_to_refusals() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        d.atm(&[
            "send",
            "a",
            "--wait",
            r#"run "$ATM" send b say hi ; say done"#,
        ]);
        // b's final text to a, and a's turn on it (which sends nothing back), end before anything is counted.
        until("a's turn on b's final text", WAIT, || {
            d.verdicts("a").len() >= 2
        });
        for (args, why) in [
            (&["send", "--reply-to", "m99", "hi"][..], "no message 'm99'"),
            (
                &["send", "--reply-to", "m2", "hi"][..],
                "m2 was neither sent by you nor to you",
            ),
            (
                &["send", "--reply-to", "m3", "a", "hi"][..],
                "--reply-to takes no NAME: the message goes to the other side of m3; put the message in quotes",
            ),
        ] {
            let output = d.spawn(args).output();
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert_eq!(String::from_utf8_lossy(&output.stderr), format!("atm: {why}\n"));
        }
        let before = d.stored().len();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(d.stored().len(), before);
    });
}

#[test]
fn replies_2_an_answer_sent_as_a_blocker_slips_in_with_the_answer_command() {
    Desk::each(&[], |d| {
        d.start("a");
        let me = person();
        d.atm(&["person", "add", "visitor", "--reach", "a"]);
        // m1 from the visitor; m2 a's plain question to the owner, then a holds its turn open.
        let first = d.spawn(&[
            "send",
            "--as",
            "@visitor",
            "a",
            "--wait",
            &format!(
                r#"run "$ATM" send {me} 'red or blue?' ; {} ; say first"#,
                hold("asked")
            ),
        ]);
        d.entered("asked");
        let answer = d.spawn(&[
            "send",
            "--reply-to",
            "m2",
            "--blocker",
            r#"run "$ATM" send --reply-to "$ID" confirmed ; say noted"#,
        ]);
        until("the answer to reach a's pipe", WAIT, || {
            d.receipts("a") == 2
        });
        d.release("asked");
        assert_eq!(answer.success(), "m3 sent to a\na: confirmed\n");
        assert_eq!(first.success(), "m1 sent to a\na: noted\nfirst\n");
        let shown = format!(
            "[m3 from {me}, {}, in reply to your m2, who cannot go on until you answer. Answer now by running: \
             {} send --reply-to m3 \"your answer\" and then carry on with what you were doing.]",
            d.sent_time("m3"),
            atm_exe().display()
        );
        let got = d.sb.logged("got");
        assert!(got.contains(&shown), "{got:?}");
    });
}

#[test]
fn replies_7_final_texts_and_notices_count_between_two_agents() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        // m2 a, m3 b's final text, m4 a, m5 b's notice (its turn fails), m6 a, m7 b's final text, m8 a,
        // m9 b's final text: eight agent messages in a row, so a's ninth is refused. A person is never a party
        // to a thread between two agents, so the reset by a person is shown in the person's thread above.
        let steps = [
            r#""$ATM" send b --wait 'say 1'"#,
            r#""$ATM" send --reply-to m3 --wait 'fail boom'"#,
            r#""$ATM" send --reply-to m5 --wait 'say 3'"#,
            r#""$ATM" send --reply-to m7 --wait 'say 4'"#,
            r#""$ATM" send --reply-to m9 nine 2>&1 || true"#,
        ];
        let script: Vec<String> = steps.iter().map(|step| format!("run {step}")).collect();
        let body = format!("{} ; say done", script.join(" ; "));
        assert_eq!(
            d.atm(&["send", "a", "--wait", &body]),
            "m1 sent to a\na: done\n"
        );
        d.ran(steps[3], "m8 sent to b\nb: 4");
        d.ran(
            steps[4],
            "atm: the thread at m9 already has 8 agent messages in a row; start a new message with atm send NAME",
        );
        let all = d.stored();
        assert_eq!(all.len(), 10, "{all:?}");
        for (id, from, reply_to, final_text, notice) in [
            ("m2", "a", None, false, false),
            ("m3", "b", Some("m2"), true, false),
            ("m4", "a", Some("m3"), false, false),
            ("m5", "b", Some("m4"), false, true),
            ("m6", "a", Some("m5"), false, false),
            ("m7", "b", Some("m6"), true, false),
            ("m8", "a", Some("m7"), false, false),
            ("m9", "b", Some("m8"), true, false),
        ] {
            let m = message(&all, id);
            assert_eq!(m.from.to_string(), from, "{id}");
            assert_eq!(m.reply_to, reply_to.map(|id| id.parse().unwrap()), "{id}");
            assert_eq!((m.final_text, m.notice), (final_text, notice), "{id}");
        }
    });
}

#[test]
fn replies_13_urgency_does_not_spread_down_a_thread() {
    Desk::each(&[], |d| {
        d.start("a");
        d.start("b");
        // m2 a's blocker to b, m3 b's final text (urgent at delivery: a asked); m4 a's plain follow-up, m5 b's
        // final text. Only m2 is stored as a blocker: nobody typed --blocker for the rest.
        let ask = r#""$ATM" send b --blocker 'say one'"#;
        let follow = r#""$ATM" send --reply-to m3 --wait 'say two'"#;
        d.atm(&[
            "send",
            "a",
            "--wait",
            &format!("run {ask} ; run {follow} ; say done"),
        ]);
        d.ran(follow, "m4 sent to b\nb: two");
        let all = d.stored();
        for (id, blocker) in [("m2", true), ("m3", false), ("m4", false), ("m5", false)] {
            assert_eq!(message(&all, id).blocker, blocker, "{id}: {all:?}");
        }
    });
}

#[test]
fn replies_14_a_slipped_late_answer_to_a_blocker_is_not_asked_again() {
    Desk::each(&[("ATM_CORE_WAIT_LIMIT_MS", "500")], |d| {
        d.start("a");
        d.start("b");
        // a's wait on its blocker m2 gives up, and a holds its turn open; b's typed answer m3 slips in.
        let late = passed_on(r#"work 1000 ; run "$ATM" send --reply-to "$ID" late ; say b done"#);
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!(
                r#"run "$ATM" send b --blocker {late} ; {} ; say done"#,
                hold("late")
            ),
        ]);
        d.entered("late");
        until("b's answer to reach a's pipe", WAIT, || {
            d.receipts("a") == 2
        });
        d.release("late");
        assert_eq!(first.success(), "m1 sent to a\na: echo: late\ndone\n");
        thread::sleep(Duration::from_secs(1));
        // No turn of its own for m3, so nothing more is stored and a took one turn.
        let all = d.stored();
        assert_eq!(all.len(), 4, "{all:?}");
        let answer = message(&all, "m3");
        assert_eq!(answer.reply_to, Some("m2".parse().unwrap()));
        // Urgent at delivery because it answers a blocker; stored as its sender typed it.
        assert!(!answer.blocker && !answer.final_text);
        assert_eq!(d.verdicts("a"), ["echo: late\ndone"]);
        assert_eq!(d.receipts("a"), 2);
        // The answerer gets no turn from it: b's only turn is the one a's blocker started.
        assert_eq!(d.verdicts("b"), ["b done"]);
    });
}

#[test]
fn replies_13_a_plain_follow_up_in_a_blocker_thread_waits_for_a_busy_agent() {
    Desk::each(&[], |d| {
        d.start("a");
        // m1 the person's blocker, m2 a's final text (urgent, because it answers m1).
        assert_eq!(
            d.atm(&["send", "a", "--blocker", "say one"]),
            "m1 sent to a\na: one\n"
        );
        let busy = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!("{} ; say busy", hold("busy")),
        ]);
        d.entered("busy");
        let receipts = d.receipts("a");
        // m4 answers m2 without --blocker: not slipped into m3's turn.
        assert_eq!(
            d.atm(&["send", "--reply-to", "m2", "say two"]),
            "m4 sent to a\n"
        );
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            d.receipts("a"),
            receipts,
            "the follow-up was written mid-turn"
        );
        d.release("busy");
        assert_eq!(busy.success(), "m3 sent to a\na: busy\n");
        until("a's answer to m4", WAIT, || d.verdicts("a").len() == 3);
        assert_eq!(d.verdicts("a"), ["one", "busy", "two"]);
        assert!(!message(&d.stored(), "m4").blocker);
    });
}

#[test]
fn replies_a_blocker_follow_up_on_a_final_text_says_its_sender_waits_and_is_asked_again() {
    Desk::each(&[], |d| {
        d.start("a");
        // m1 the person's blocker, m2 a's final text answering it.
        assert_eq!(
            d.atm(&["send", "a", "--blocker", "say one"]),
            "m1 sent to a\na: one\n"
        );
        d.atm(&["person", "add", "visitor", "--reach", "a"]);
        let busy = d.spawn(&[
            "send",
            "--as",
            "@visitor",
            "a",
            "--wait",
            &format!("{} ; say busy", hold("busy")),
        ]);
        d.entered("busy");
        // m4 points at m2 and its sender typed --blocker: slipped in, and the person waits.
        let asked = d.spawn(&["send", "--reply-to", "m2", "--blocker", "say three"]);
        until("m4 to reach a's pipe", WAIT, || d.receipts("a") == 3);
        d.release("busy");
        assert_eq!(busy.success(), "m3 sent to a\na: three\nbusy\n");
        // The fake ignores the slip line, so m4 is asked again in a turn of its own, which answers it.
        assert_eq!(asked.success(), "m4 sent to a\na: three\n");
        let shown = format!(
            "[m4 from {}, {}, in reply to your m2, who cannot go on until you answer. Answer now by running: \
             {} send --reply-to m4 \"your answer\" and then carry on with what you were doing.]",
            person(),
            d.sent_time("m4"),
            atm_exe().display()
        );
        let got = d.sb.logged("got");
        assert!(got.contains(&shown), "{got:?}");
        assert_eq!(d.verdicts("a"), ["one", "three\nbusy", "three"]);
    });
}

#[test]
fn replies_a_blocker_counter_question_to_a_blocker_says_its_sender_waits_and_is_asked_again() {
    Desk::each(&[("ATM_CORE_WAIT_LIMIT_MS", "1000")], |d| {
        d.start("a");
        d.start("b");
        // a's wait on its blocker m2 gives up and a holds its turn open; b answers with a counter-question m3
        // sent with --blocker, which slips into a's turn.
        let counter = passed_on(
            r#"work 1500 ; run "$ATM" send --reply-to "$ID" --blocker 'which one?' ; say b done"#,
        );
        let first = d.spawn(&[
            "send",
            "a",
            "--wait",
            &format!(
                r#"run "$ATM" send b --blocker {counter} ; {} ; say done"#,
                hold("counter")
            ),
        ]);
        d.entered("counter");
        until("b's counter-question to reach a's pipe", WAIT, || {
            d.receipts("a") == 2
        });
        d.release("counter");
        assert_eq!(first.success(), "m1 sent to a\na: echo: which one?\ndone\n");
        let shown = format!(
            "[m3 from b, {}, in reply to your m2, who cannot go on until you answer. Answer now by running: \
             {} send --reply-to m3 \"your answer\" and then carry on with what you were doing.]",
            d.sent_time("m3"),
            atm_exe().display()
        );
        let got = d.sb.logged("got");
        assert!(got.contains(&shown), "{got:?}");
        // a is asked again in a turn of its own, whose final text answers m3.
        until("a's answer to m3", WAIT, || {
            d.stored()
                .iter()
                .any(|m| m.reply_to == Some("m3".parse().unwrap()))
        });
        let all = d.stored();
        let back = all
            .iter()
            .find(|m| m.reply_to == Some("m3".parse().unwrap()))
            .unwrap();
        assert_eq!(
            (back.from.to_string(), back.to.to_string()),
            ("a".into(), "b".into())
        );
        assert_eq!(back.body, "echo: which one?");
        assert!(back.final_text);
        assert!(message(&all, "m3").blocker);
    });
}
