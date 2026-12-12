//! Freehand through the real binaries: `atmd` starts a scripted stand-in for `freehand acp` (tests/bin/fake-freehand),
//! opens its session, and messages go in and answers come out.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]
#![cfg(feature = "freehand")]

mod support;

use atm_core::message::Message;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{agent_id, Atmd, Sandbox};

const WAIT: Duration = Duration::from_secs(10);

struct Desk {
    _daemon: Atmd,
    sb: Sandbox,
}

impl Desk {
    fn new() -> Self {
        let sb = Sandbox::scripted();
        Self {
            _daemon: sb.atmd(&[]),
            sb,
        }
    }

    fn spawn(&self, args: &[&str]) -> Cli {
        let child = Command::new(Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm"))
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
            label: format!("atm {args:?}"),
        }
    }

    fn atm(&self, args: &[&str]) -> String {
        self.spawn(args).success()
    }

    fn entered(&self, gate: &str) {
        until(gate, || {
            self.sb.dir.path().join(format!("{gate}.entered")).exists()
        });
    }

    fn release(&self, gate: &str) {
        fs::write(self.sb.dir.path().join(format!("{gate}.release")), "").unwrap();
    }

    fn stored(&self) -> Vec<Message> {
        json_lines(&self.sb.paths.log())
    }

    /// What the stand-in was written, one JSON-RPC method per line read.
    fn read_by_freehand(&self) -> Vec<String> {
        self.sb.logged("in")
    }

    /// The lines of the agent's output that answer a request, by request id.
    fn responses(&self, agent: &str) -> Vec<Value> {
        json_lines::<Value>(&self.sb.paths.output(&agent_id(agent)))
            .into_iter()
            .filter(|line| line.get("method").is_none())
            .collect()
    }
}

struct Cli {
    child: Option<Child>,
    label: String,
}

impl Cli {
    fn output(mut self) -> (bool, String) {
        until(&self.label, || {
            self.child.as_mut().unwrap().try_wait().unwrap().is_some()
        });
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        (output.status.success(), stdout)
    }

    fn success(self) -> String {
        let label = self.label.clone();
        let (ok, stdout) = self.output();
        assert!(ok, "{label}: {stdout}");
        stdout
    }

    /// A send that waited and got a notice in place of an answer: the command fails and prints the notice.
    fn notice(self) -> String {
        let label = self.label.clone();
        let (ok, stdout) = self.output();
        assert!(!ok, "{label}: {stdout}");
        stdout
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

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn json_lines<T: serde::de::DeserializeOwned>(path: &Path) -> Vec<T> {
    // A file being written can end in a partial line. Ignore only that line.
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_freehand_agent_is_opened_once_then_messaged_and_answered() {
    let d = Desk::new();
    d.atm(&["start", "a", "--harness", "freehand", "--model", "m1"]);
    assert_eq!(d.sb.logged("argv"), ["--model m1 acp"]);
    assert_eq!(
        d.sb.logged("home"),
        [d.sb.user_home().join(".freehand").to_str().unwrap()],
        "FREEHAND_HOME names the login folder"
    );

    let answer = d.atm(&[
        "send",
        "a",
        "--wait",
        "chat Looking first. ; tool ls ; say Two files.",
    ]);
    assert_eq!(answer, "m1 sent to a\na: Two files.\n");
    // The session was opened in the agent's folder before the prompt was written.
    let folder = fs::canonicalize(d.sb.dir.path()).unwrap();
    assert_eq!(d.sb.logged("session"), [folder.to_str().unwrap()]);
    assert_eq!(
        d.read_by_freehand(),
        ["initialize idle", "session/new idle", "session/prompt idle"]
    );
    // The first message carries atm's intro, as on every harness.
    assert!(d.sb.logged("text")[0].contains("You are the agent \"a\""));

    // The next message is another prompt in the same session.
    let answer = d.atm(&["send", "a", "--wait", "say Again."]);
    assert_eq!(answer, "m3 sent to a\na: Again.\n");
    assert_eq!(d.sb.logged("session").len(), 1);
    assert_eq!(d.read_by_freehand().len(), 4);
    assert!(d.sb.logged("refused").is_empty());
}

#[test]
fn nothing_is_written_into_a_running_freehand_turn_and_an_interrupt_cancels_it() {
    let d = Desk::new();
    d.atm(&["start", "a", "--harness", "freehand"]);

    // A blocker sent while a turn runs starts the next turn: Freehand would refuse it mid-turn.
    let first = d.spawn(&["send", "a", "--wait", "gate one ; say First."]);
    d.entered("one");
    let second = d.spawn(&["send", "a", "--blocker", "say Second."]);
    until("the blocker to be stored", || d.stored().len() == 2);
    d.release("one");
    assert_eq!(first.success(), "m1 sent to a\na: First.\n");
    assert_eq!(second.success(), "m2 sent to a\na: Second.\n");
    assert!(
        d.sb.logged("refused").is_empty(),
        "no prompt met a busy session"
    );

    // An interrupt is `session/cancel`: the turn ends cancelled and its sender is told who ended it.
    let third = d.spawn(&["send", "a", "--wait", "gate two ; say Never."]);
    d.entered("two");
    let interrupted = d.atm(&["interrupt", "a"]);
    assert!(interrupted.contains("turn"), "{interrupted}");
    let notice = third.notice();
    assert!(
        notice.starts_with("m5 sent to a\na's turn was interrupted by @"),
        "{notice}"
    );
    let responses = d.responses("a");
    assert!(
        responses
            .iter()
            .any(|line| line["result"] == json!({"stopReason": "cancelled"})),
        "{responses:?}"
    );
    assert!(
        responses.iter().any(|line| line["result"] == json!({})
            && line["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("cancel:"))),
        "{responses:?}"
    );

    // The agent is still there, in the same session.
    let answer = d.atm(&["send", "a", "--wait", "say Back."]);
    assert!(answer.ends_with("a: Back.\n"), "{answer}");
    assert_eq!(d.sb.logged("session").len(), 1);
}

#[test]
fn a_prompt_freehand_refuses_reaches_its_sender_with_the_reason() {
    let d = Desk::new();
    fs::write(d.sb.dir.path().join("no-login"), "").unwrap();
    d.atm(&["start", "a", "--harness", "freehand"]);
    let notice = d.spawn(&["send", "a", "--wait", "say Hello."]).notice();
    assert_eq!(
        notice,
        "m1 sent to a\na could not be given your message (Authentication required. Run `freehand login` in a \
         terminal first.)\n"
    );
    assert_eq!(d.sb.logged("refused").len(), 3, "tried three times");
}

#[test]
fn a_seats_soul_opens_its_first_message() {
    let d = Desk::new();
    let soul = "- Write with care: \"steady\".";
    d.sb.call(
        "seat.new",
        json!({"name": "sitter", "harness": "freehand", "responsibilities": "Own the release notes."}),
    )
    .unwrap();
    fs::write(d.sb.paths.seat_soul(&"sitter".parse().unwrap()), soul).unwrap();
    d.sb.call(
        "start",
        json!({"seat": "sitter", "dir": d.sb.dir.path(), "args": ["--provider", "x"]}),
    )
    .unwrap();
    // Freehand has no flag for it: its own options (the default model, as the seat names none), the caller's among
    // them, and nothing else before `acp`.
    assert_eq!(
        d.sb.logged("argv"),
        ["--model gpt-6.2-astra --provider x acp"]
    );
    let answer = d.atm(&["send", "sitter", "--wait", "say Read."]);
    assert!(answer.ends_with("sitter: Read.\n"), "{answer}");
    let first = d.sb.logged("text").remove(0).replace("\\n", "\n");
    assert!(
        first.contains(&format!(
            "Soul:\n{soul}\nResponsibilities:\nOwn the release notes."
        )),
        "{first}"
    );
}
