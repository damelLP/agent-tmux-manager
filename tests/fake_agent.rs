#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use serde_json::{json, Value};
#[cfg(feature = "pi")]
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
#[cfg(feature = "pi")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(feature = "pi")]
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use support::{Atmd, Sandbox};

struct Fake {
    process: Atmd,
    sb: Sandbox,
    output: Receiver<Value>,
}

impl Fake {
    fn start(harness: &str) -> Self {
        let sb = Sandbox::scripted();
        let bin = sb.dir.path().join("bin").join(harness);
        // A concurrent fork can briefly inherit the writable fd from another test's file copy.
        // Read the script via Python here; the launcher test below still exercises direct exec.
        let mut process = Atmd {
            child: Command::new("python3")
                .arg(bin)
                .env("FAKE_LOG", &sb.log)
                .env("FAKE_ATM", "/fake path/atm")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        };
        let (send, output) = mpsc::channel();
        let stdout = process.child.stdout.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if send.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            process,
            sb,
            output,
        }
    }

    fn send(&mut self, value: Value) {
        writeln!(self.process.child.stdin.as_mut().unwrap(), "{value}").unwrap();
    }

    fn next(&self) -> Value {
        self.output.recv_timeout(Duration::from_secs(3)).unwrap()
    }

    fn claude(&mut self, uuid: &str, text: &str) {
        self.send(json!({"type":"user", "uuid":uuid, "message":{"role":"user", "content":text}}));
        self.lifecycle(uuid, "queued");
    }

    fn lifecycle(&self, uuid: &str, state: &str) {
        assert_eq!(
            self.next(),
            json!({"type":"command_lifecycle", "command_uuid":uuid, "state":state})
        );
    }

    fn result(&self, text: &str, uuids: &[&str]) {
        assert_eq!(
            self.next(),
            json!({"type":"result", "subtype":"success", "is_error":false,
                   "result":text, "user_message_uuids":uuids})
        );
        for uuid in uuids {
            self.lifecycle(uuid, "completed");
        }
    }

    fn pi(&mut self, id: &str, command: &str, text: &str) {
        self.send(json!({"id":id, "type":command, "message":text}));
    }

    fn disposition(&self, id: &str, command: &str, disposition: &str) {
        assert_eq!(
            self.next(),
            json!({"id":id, "type":"response", "command":command, "success":true,
                   "data":{"disposition":disposition}})
        );
        // Captured: pi 1.6.1, 2026-12-04: a prompt that starts a run is followed by agent_start.
        if disposition == "started" {
            assert_eq!(self.next(), json!({"type":"agent_start"}));
        }
    }

    fn taken(&self, text: &str) {
        assert_eq!(
            self.next(),
            json!({"type":"message_end", "message":{"role":"user",
                   "content":[{"type":"text", "text":text}]}})
        );
    }

    fn pi_turn_end(&self, reason: &str, content: Value) {
        assert_eq!(
            self.next(),
            json!({"type":"turn_end", "message":{"role":"assistant", "stopReason":reason,
                   "content":content}})
        );
    }

    fn pi_settled(&self) {
        assert_eq!(
            self.next(),
            json!({"type":"agent_end", "willRetry":false, "messages":[]})
        );
        assert_eq!(
            self.next(),
            json!({"type":"agent_settled", "aborted":false})
        );
    }
}

#[test]
fn claude_one_turn() {
    let mut fake = Fake::start("claude");
    fake.claude("one", "first line\nlast line");
    fake.lifecycle("one", "started");
    fake.result("echo: last line", &["one"]);
    assert_eq!(fake.sb.logged("got"), ["first line"]);
    assert_eq!(fake.sb.logged("pid"), [fake.process.child.id().to_string()]);
}

#[test]
fn claude_line_at_a_gap_is_blended() {
    let mut fake = Fake::start("claude");
    fake.claude("one", "work 300 ; say done");
    fake.lifecycle("one", "started");
    thread::sleep(Duration::from_millis(100));
    fake.claude("two", "say side");
    fake.lifecycle("two", "started");
    fake.result("side\ndone", &["one", "two"]);
}

#[test]
fn claude_line_during_think_gets_its_own_turn() {
    let mut fake = Fake::start("claude");
    fake.claude("one", "think 300 ; say first");
    fake.lifecycle("one", "started");
    fake.claude("two", "say second");
    fake.result("first", &["one"]);
    fake.lifecycle("two", "started");
    fake.result("second", &["two"]);
}

#[test]
fn pi_prompt_then_steer() {
    let mut fake = Fake::start("pi");
    let first = "work 300 ; say done";
    fake.pi("p1", "prompt", first);
    fake.disposition("p1", "prompt", "started");
    fake.taken(first);
    fake.pi("s1", "steer", "say side");
    fake.disposition("s1", "steer", "queued");
    fake.pi_turn_end("toolUse", json!([]));
    fake.taken("say side");
    fake.pi_turn_end("stop", json!([{"type":"text", "text":"side\ndone"}]));
    fake.pi_settled();
}

#[test]
fn pi_prompt_while_busy_is_refused() {
    let mut fake = Fake::start("pi");
    let first = "think 300 ; say done";
    fake.pi("p1", "prompt", first);
    fake.disposition("p1", "prompt", "started");
    fake.taken(first);
    fake.pi("p2", "prompt", "say unwanted");
    let refused = fake.next();
    assert_eq!(refused["id"], "p2");
    assert_eq!(refused["type"], "response");
    assert_eq!(refused["success"], false);
    assert!(refused["error"].as_str().is_some_and(|s| !s.is_empty()));
    fake.pi_turn_end("stop", json!([{"type":"text", "text":"done"}]));
    fake.pi_settled();
    assert_eq!(fake.sb.logged("got"), [first]);
}

#[test]
fn pi_streaming_prompt_starts_or_queues() {
    let mut fake = Fake::start("pi");
    let first = "think 300 ; say first";
    for (id, text, disposition) in [("p1", first, "started"), ("p2", "say second", "queued")] {
        fake.send(json!({"id":id, "type":"prompt", "message":text, "streamingBehavior":"steer"}));
        fake.disposition(id, "prompt", disposition);
        if id == "p1" {
            fake.taken(first);
        }
    }
    fake.pi_turn_end("stop", json!([{"type":"text", "text":"first"}]));
    fake.taken("say second");
    fake.pi_turn_end("stop", json!([{"type":"text", "text":"second"}]));
    fake.pi_settled();
}

#[test]
fn pi_idle_steer_does_not_start_a_turn() {
    let mut fake = Fake::start("pi");
    fake.pi("s1", "steer", "say side");
    fake.disposition("s1", "steer", "queued");
    assert_eq!(
        fake.output.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    assert!(fake.sb.logged("got").is_empty());
}

#[test]
fn deaf_pauses_reading_until_the_gap() {
    let mut fake = Fake::start("claude");
    fake.claude("one", "deaf 300 ; say done");
    fake.lifecycle("one", "started");
    fake.send(
        json!({"type":"user", "uuid":"two", "message":{"role":"user", "content":"say side"}}),
    );
    assert_eq!(
        fake.output.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    fake.lifecycle("two", "queued");
    fake.lifecycle("two", "started");
    fake.result("side\ndone", &["one", "two"]);
}

#[test]
fn run_substitutes_atm_and_id() {
    let mut fake = Fake::start("claude");
    let cmd = r#"printf '%s %s' "$ATM" "$ID"; exit 7"#;
    fake.claude(
        "one",
        &format!("[m17 from @owner] [m18]\nrun {cmd} ; say done ; exactly"),
    );
    fake.lifecycle("one", "started");
    fake.result("done ; exactly", &["one"]);
    assert_eq!(
        fake.sb.logged("ran"),
        [format!("{cmd} -> 7: /fake path/atm m17")]
    );
}

#[test]
fn fail_and_die() {
    let mut fake = Fake::start("claude");
    fake.claude("one", "fail bad turn");
    fake.lifecycle("one", "started");
    assert_eq!(
        fake.next(),
        json!({"type":"result", "subtype":"bad turn", "is_error":true, "user_message_uuids":["one"]})
    );
    fake.lifecycle("one", "completed");
    fake.claude("two", "die");
    fake.lifecycle("two", "started");
    assert_eq!(
        fake.output.recv_timeout(Duration::from_secs(3)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    fake.process.child.wait().unwrap();
}

#[test]
fn pi_failed_turn_settles() {
    let mut fake = Fake::start("pi");
    fake.pi("p1", "prompt", "fail error");
    fake.disposition("p1", "prompt", "started");
    fake.taken("fail error");
    fake.pi_turn_end("error", json!([]));
    fake.pi_settled();
}

#[cfg(feature = "pi")]
#[test]
fn launch_scripted_uses_sandbox_state() {
    let sb = Sandbox::scripted();
    let record = support::launch_scripted(&sb, "agent", "pi");
    assert_eq!(record.harness, "pi");
    let mut input = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(record.input)
        .unwrap();
    let cmd = r#"printf '%s %s' "$ATM" "$ATM_CORE_HOME""#;
    let prompt = json!({"id":"p1", "type":"prompt", "message":format!("run {cmd}")});
    writeln!(input, "{prompt}").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let ran = loop {
        let ran = sb.logged("ran");
        if !ran.is_empty() {
            break ran;
        }
        assert!(Instant::now() < deadline, "script did not log its command");
        thread::sleep(Duration::from_millis(10));
    };
    let atm = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    assert_eq!(
        ran,
        [format!(
            "{cmd} -> 0: {} {}",
            atm.display(),
            sb.paths.root.display()
        )]
    );
}

#[test]
fn claude_reports_tool_calls_and_an_interrupt_stops_the_running_one() {
    let mut fake = Fake::start("claude");
    let interrupt = |id: &str| json!({"type":"control_request", "request_id":id, "request":{"subtype":"interrupt"}});
    let answered = |id: &str| {
        json!({"type":"control_response",
               "response":{"subtype":"success", "request_id":id, "response":{"still_queued":[]}}})
    };
    let call = |n: u64, input| {
        json!({"type":"assistant", "message":{"role":"assistant", "content":[{"type":"tool_use",
               "id":format!("toolu_{n}"), "name":"Bash", "input":input}]}})
    };
    let result = |n: u64, body: &str, failed: bool| {
        json!({"type":"user", "message":{"role":"user", "content":[{"type":"tool_result",
               "tool_use_id":format!("toolu_{n}"), "content":body, "is_error":failed}]}})
    };
    // Idle: the interrupt is answered and nothing else happens.
    fake.send(interrupt("r0"));
    assert_eq!(fake.next(), answered("r0"));

    fake.claude("one", "tool Bash ls ; slow 5000 Bash sleep 5 ; say never");
    fake.lifecycle("one", "started");
    assert_eq!(fake.next(), call(1, json!({"command":"ls"})));
    assert_eq!(fake.next(), result(1, "Bash ls: result 1", false));
    assert_eq!(fake.next(), call(2, json!({"command":"sleep 5"})));
    let started = Instant::now();
    fake.send(interrupt("r1"));
    // In the real order: the answer, the stopped tool, the interrupt's own line, the turn's end.
    assert_eq!(fake.next(), answered("r1"));
    assert_eq!(
        fake.next(),
        result(
            2,
            "The user doesn't want to proceed with this tool use.",
            true
        )
    );
    assert_eq!(
        fake.next(),
        json!({"type":"user", "message":{"role":"user",
               "content":[{"type":"text", "text":"[Request interrupted by user for tool use]"}]}})
    );
    assert_eq!(
        fake.next(),
        json!({"type":"result", "subtype":"error_during_execution", "is_error":true,
               "terminal_reason":"aborted_tools", "user_message_uuids":["one"]})
    );
    fake.lifecycle("one", "completed");
    assert!(started.elapsed() < Duration::from_secs(2));
    // It stays up.
    fake.claude("two", "say after");
    fake.lifecycle("two", "started");
    fake.result("after", &["two"]);
}

#[test]
fn pi_reports_tool_calls_and_an_abort_stops_the_running_one() {
    let mut fake = Fake::start("pi");
    let start = |n: u64, command: &str| {
        json!({"type":"tool_execution_start", "toolCallId":format!("toolu_{n}"), "toolName":"bash",
               "args":{"command":command}})
    };
    let end = |n: u64, body: &str, failed: bool| {
        json!({"type":"tool_execution_end", "toolCallId":format!("toolu_{n}"), "toolName":"bash",
               "isError":failed, "result":{"content":[{"type":"text", "text":body}]}})
    };
    let done = |id: &str| json!({"id":id, "type":"response", "command":"abort", "success":true});
    // Idle: the abort is answered and nothing else happens.
    fake.send(json!({"id":"ab-0", "type":"abort"}));
    assert_eq!(fake.next(), done("ab-0"));

    let first = "tool bash ls ; slow 5000 bash sleep 5 ; say never";
    fake.pi("p1", "prompt", first);
    fake.disposition("p1", "prompt", "started");
    fake.taken(first);
    assert_eq!(fake.next(), start(1, "ls"));
    assert_eq!(fake.next(), end(1, "bash ls: result 1", false));
    assert_eq!(fake.next(), start(2, "sleep 5"));
    fake.send(json!({"id":"ab-1", "type":"abort"}));
    // In the real order: the killed tool, the turn's end, and the abort's answer last.
    assert_eq!(fake.next(), end(2, "Command aborted", true));
    fake.pi_turn_end("aborted", json!([]));
    assert_eq!(
        fake.next(),
        json!({"type":"agent_end", "willRetry":false, "messages":[]})
    );
    assert_eq!(fake.next(), json!({"type":"agent_settled", "aborted":true}));
    assert_eq!(fake.next(), done("ab-1"));
}
