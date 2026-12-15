//! send (with and without `reply_to`), quiet and waiting, through a real `atmd` and the scripted fake agent. The test is the person.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::{self, CallError, Lines};
use atm_core::address::Address;
use atm_core::limits::MAX_BODY;
use atm_core::message::Message;
use atm_protocol::{code, AgentStatus, Answer, Sent, StatusLine, Work};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use support::{sent_time, Atmd, Sandbox};

const WAIT: Duration = Duration::from_secs(10);

/// One `atmd` on a temp state folder, with the scripted fake as `claude` and `pi`.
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

    fn atm(&self, args: &[&str]) {
        let output = self.sb.atm(args);
        assert!(
            output.status.success(),
            "atm {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn start(&self, id: &str) {
        self.atm(&["start", id, "--harness", "claude"]);
    }

    /// Sends without waiting.
    fn post(&self, to: &str, body: &str) -> Sent {
        let sent = self.sb.call("send", json!({"to": to, "body": body}));
        let sent: Sent = serde_json::from_value(sent.unwrap()).unwrap();
        assert!(!sent.waiting);
        sent
    }

    /// Sends and keeps the connection, on which the answer comes.
    fn open(&self, to: &str, body: &str, blocker: bool) -> (Sent, Lines) {
        self.open_send(json!({"to": to, "body": body, "blocker": blocker, "wait": true}))
    }

    fn open_send(&self, params: Value) -> (Sent, Lines) {
        let mut lines = client::open(&self.sb.paths.socket(), "send", params, WAIT).unwrap();
        let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
        assert!(sent.waiting);
        (sent, lines)
    }

    /// Sends, waits, and returns the message and its answer.
    fn ask(&self, to: &str, body: &str) -> (Sent, Message) {
        let (sent, mut lines) = self.open(to, body, false);
        (sent, answer(&mut lines))
    }

    fn refusal(&self, method: &str, params: Value) -> (String, String) {
        match self.sb.call(method, params) {
            Err(CallError::Daemon(error)) => (error.code, error.message),
            other => panic!("expected a refusal of {method}, got {other:?}"),
        }
    }

    /// Every stored message, read from the log as `atmd` left it.
    fn stored(&self) -> Vec<Message> {
        fs::read_to_string(self.sb.paths.log())
            .unwrap_or_default()
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn replies_to(&self, id: &atm_core::id::MessageId) -> Vec<Message> {
        let mut all = self.stored();
        all.retain(|m| m.reply_to.as_ref() == Some(id));
        all
    }

    /// The one message `from` sent that is not a reply: what an agent's `atm send` stored.
    fn sent_by(&self, from: &str) -> Message {
        let from = Address::Agent(from.into());
        let mut all = self.stored();
        all.retain(|m| m.from == from && m.reply_to.is_none());
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.sb.log).unwrap_or_default()
    }

    /// The first line each agent was shown for each message it took.
    fn got(&self) -> Vec<String> {
        self.sb.logged("got")
    }

    fn wait_at_gate(&self, name: &str) {
        let entered = self.sb.dir.path().join(format!("{name}.entered"));
        until(&format!("the harness to enter {name}"), || entered.exists());
    }

    fn wait_queued(&self, count: usize) {
        until("the mid-turn inputs to reach the harness", || {
            self.sb
                .logged("in")
                .iter()
                .filter(|line| line.ends_with(" busy"))
                .count()
                >= count
        });
    }

    fn status_when(&self, agent: &str, matches: impl Fn(&AgentStatus) -> bool) {
        let mut lines = client::open(
            &self.sb.paths.socket(),
            "status",
            json!({"follow": true}),
            WAIT,
        )
        .unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "status for {agent} never matched");
            let line = lines.next(Some(left)).unwrap().unwrap();
            let status: StatusLine = serde_json::from_value(line).unwrap();
            if status.agents.iter().any(|a| a.id == agent && matches(a)) {
                return;
            }
        }
    }

    fn assert_fyi_turn(&self, fyis: &[Message], wake: &Sent, turns: usize) {
        let prompts = self.sb.logged("text");
        assert_eq!(prompts.len(), turns, "{prompts:?}");
        let prompt = prompts.last().unwrap();
        let mut previous = None;
        for message in fyis {
            assert!(message.fyi && !message.wants_answer());
            let header = format!("[{} from {},", message.id, message.from);
            let offset = prompt.find(&header).unwrap();
            assert!(
                previous.is_none_or(|previous| offset > previous),
                "{prompt}"
            );
            previous = Some(offset);
            let (header, body) = prompt.get(offset..).unwrap().split_once("\\n").unwrap();
            assert!(header.ends_with("FYI; no answer needed]"), "{prompt}");
            assert!(
                body.starts_with(&format!("> {}\\n", message.body)),
                "{prompt}"
            );
            assert!(self.replies_to(&message.id).is_empty());
        }
        assert!(
            prompt.find(&format!("[{} from ", wake.id)).unwrap() > previous.unwrap(),
            "{prompt}"
        );
    }
}

/// The second line of a waiting send, which must carry a reply.
fn answer(lines: &mut Lines) -> Message {
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    answer.reply.expect("an answer, not `no answer yet`")
}

/// The first line an agent is shown when a reply starts a turn.
fn reply_line(reply: &Message, from: impl std::fmt::Display) -> String {
    let atm = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    format!(
        "[{} from {from}, {}, in reply to your {}. What you say at the end of this turn is sent to nobody; to \
         tell someone, run: {} send NAME \"text\"]",
        reply.id,
        sent_time(reply.at),
        reply.reply_to.unwrap(),
        atm.display()
    )
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The person running this test, as `id` names them.
fn me() -> Address {
    let id = Command::new("id").arg("-un").output().unwrap();
    assert!(id.status.success());
    Address::Person(String::from_utf8(id.stdout).unwrap().trim().to_owned())
}

fn agent(id: &str) -> Address {
    Address::Agent(id.into())
}

#[test]
fn send_stores_and_answers() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, reply) = desk.ask("a", "say hello");
    assert_eq!((sent.id, sent.to.as_str()), ("m1".parse().unwrap(), "a"));
    assert_eq!(reply.body, "hello");
    assert_eq!(reply.reply_to, Some("m1".parse().unwrap()));

    let stored = desk.stored();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].id, "m1".parse().unwrap());
    assert_eq!((&stored[0].from, &stored[0].to), (&me(), &agent("a")));
    assert_eq!(stored[0].body, "say hello");
    assert!(!stored[0].blocker && !stored[0].notice && stored[0].reply_to.is_none());
    assert_eq!(stored[1], reply);
    assert_eq!((&reply.from, &reply.to), (&agent("a"), &me()));
}

#[test]
fn remote_names_are_still_refused_by_local_commands() {
    let desk = Desk::new(&[]);
    let commit = "a".repeat(40);
    for (args, why) in [
        (
            &["send", "--as", "@ada@south", "reviewer", "hi"][..],
            "bad address '@ada@south'",
        ),
        (
            &[
                "schedule", "add", "reviewer", "--for", "x@south", "--in", "1h", "hi",
            ][..],
            "a schedule is for a person or an agent in this install; x@south is in another one",
        ),
        (
            &["update", &commit, "--notify", "x@south"][..],
            "bad address 'x@south'",
        ),
    ] {
        let output = desk.sb.atm(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.stderr, format!("atm: {why}\n").as_bytes());
    }
    assert!(desk.stored().is_empty());
}

#[test]
fn idle_fyis_wait_and_arrive_in_order_with_one_waking_message() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.atm(&["person", "add", "visitor", "--reach", "a"]);
    desk.atm(&["send", "--fyi", "--as", "@visitor", "a", "first context"]);
    desk.atm(&["send", "--fyi", "a", "second context"]);
    let fyis = desk.stored();
    assert_eq!(fyis.len(), 2);
    let second = fyis[1].id.to_string();
    desk.status_when("a", |a| {
        a.work == Work::Idle && a.untaken == [second.as_str()]
    });
    assert!(desk.got().is_empty());

    let (wake, reply) = desk.ask("a", "say woke once");
    assert_eq!(reply.reply_to, Some(wake.id));
    assert_eq!(reply.to, me());
    assert_eq!(reply.body, "woke once");
    desk.assert_fyi_turn(&fyis, &wake, 1);
}

#[test]
fn busy_fyi_waits_past_the_end_and_a_plain_edit_keeps_it_passive() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (held, mut response) = desk.open("a", "gate held ; say finished", false);
    let held_id = held.id.to_string();
    desk.status_when(
        "a",
        |a| matches!(&a.work, Work::Working { message: Some(id), .. } if id == &held_id),
    );
    desk.atm(&["send", "--fyi", "a", "old context"]);
    let old = desk.stored().into_iter().find(|m| m.fyi).unwrap();
    desk.atm(&["send", "--edits", &old.id.to_string(), "new context"]);
    let edited = desk
        .stored()
        .into_iter()
        .find(|m| m.edits == Some(old.id))
        .unwrap();
    assert!(edited.fyi);
    let edited_id = edited.id.to_string();
    desk.status_when("a", |a| {
        a.work != Work::Idle && a.untaken == [edited_id.as_str()]
    });

    fs::write(desk.sb.dir.path().join("held.release"), "").unwrap();
    assert_eq!(answer(&mut response).body, "finished");
    desk.status_when("a", |a| {
        a.work == Work::Idle && a.untaken == [edited_id.as_str()]
    });
    assert_eq!(desk.got().len(), 1);
    let (wake, reply) = desk.ask("a", "say second turn");
    assert_eq!(reply.body, "second turn");
    desk.assert_fyi_turn(&[edited], &wake, 2);
    assert!(!desk.sb.logged("text")[1].contains("old context"));
}

#[test]
fn fyi_stays_pending_across_daemon_restart() {
    let mut desk = Desk::new(&[]);
    desk.start("a");
    desk.atm(&["send", "--fyi", "a", "durable context"]);
    let fyis = desk.stored();
    let id = fyis[0].id.to_string();
    desk.status_when("a", |a| a.work == Work::Idle && a.untaken == [id.as_str()]);
    desk.restart();
    desk.status_when("a", |a| a.work == Work::Idle && a.untaken == [id.as_str()]);
    assert!(desk.got().is_empty());
    let (wake, reply) = desk.ask("a", "say survived");
    assert_eq!(reply.body, "survived");
    desk.assert_fyi_turn(&fyis, &wake, 1);
}

#[test]
fn stopping_notifies_each_sender_once_about_undelivered_fyis() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.atm(&["person", "add", "visitor", "--reach", "a"]);
    desk.atm(&["send", "--fyi", "a", "context already seen"]);
    let seen = desk.stored()[0].id;
    desk.ask("a", "say context taken");

    let (held, mut response) = desk.open("a", "gate held ; say never", true);
    let held_id = held.id.to_string();
    desk.status_when(
        "a",
        |a| matches!(&a.work, Work::Working { message: Some(id), .. } if id == &held_id),
    );
    desk.atm(&["send", "--fyi", "a", "queued one"]);
    desk.atm(&["send", "--fyi", "a", "queued two"]);
    desk.atm(&["send", "--fyi", "--as", "@visitor", "a", "visitor context"]);
    let queued: Vec<_> = desk
        .stored()
        .into_iter()
        .filter(|m| m.fyi && m.id != seen)
        .collect();
    assert_eq!(queued.len(), 3);
    desk.atm(&["stop", "a"]);

    let to_owner = answer(&mut response);
    assert!(to_owner.notice);
    assert_eq!(to_owner.to, me());
    assert_eq!(to_owner.reply_to, Some(held.id));
    assert_eq!(to_owner.also_answers, [queued[0].id, queued[1].id]);
    assert_eq!(
        to_owner.body,
        format!(
            "a stopped before answering: {}; FYIs {}, {} were not delivered",
            held.id, queued[0].id, queued[1].id
        )
    );
    let to_visitor = desk.replies_to(&queued[2].id);
    assert_eq!(to_visitor.len(), 1);
    assert!(to_visitor[0].notice);
    assert_eq!(to_visitor[0].to.to_string(), "@visitor");
    assert_eq!(
        to_visitor[0].body,
        format!("a stopped: FYI {} was not delivered", queued[2].id)
    );
    assert_eq!(desk.stored().iter().filter(|m| m.notice).count(), 2);
    assert!(desk.replies_to(&seen).is_empty());
}

#[test]
fn fyi_to_a_person_is_refused_but_an_ordinary_send_works() {
    let desk = Desk::new(&[]);
    desk.atm(&["person", "add", "visitor", "--reach", "a"]);
    let output = desk.sb.atm(&["send", "--fyi", "@visitor", "context"]);
    assert!(!output.status.success() && output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "atm: --fyi is only for agents; send to a person without --fyi\n"
    );
    assert!(desk.stored().is_empty());
    desk.post("@visitor", "context");
    assert_eq!(desk.stored()[0].to.to_string(), "@visitor");
}

#[test]
fn fyi_conflicts_print_one_line_with_an_alternative() {
    let desk = Desk::new(&[]);
    for (args, params, why) in [
        (
            &["--blocker", "a", "hi"][..],
            json!({"fyi": true, "to": "a", "body": "hi", "blocker": true}),
            "--fyi cannot wait or interrupt; drop --fyi to use --blocker or --wait",
        ),
        (
            &["--wait", "a", "hi"],
            json!({"fyi": true, "to": "a", "body": "hi", "wait": true}),
            "--fyi cannot wait or interrupt; drop --fyi to use --blocker or --wait",
        ),
        (
            &["--reply-to", "m1", "hi"],
            json!({"fyi": true, "reply_to": "m1", "body": "hi"}),
            "--fyi cannot use --reply-to; give a NAME instead or drop --fyi to reply",
        ),
        (
            &["--edits", "m1", "hi"],
            json!({"fyi": true, "edits": "m1", "body": "hi"}),
            "--edits keeps the original delivery mode; edit without --fyi",
        ),
        (
            &["a", "/clear"],
            json!({"fyi": true, "to": "a", "body": "/clear"}),
            "--fyi cannot send a bare slash command; drop --fyi to run the command",
        ),
    ] {
        let output = desk.sb.atm(&[&["send", "--fyi"][..], args].concat());
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("atm: {why}\n")
        );
        assert_eq!(
            desk.refusal("send", params),
            (code::INVALID_PARAMS.to_owned(), why.to_owned())
        );
    }
    assert!(desk.stored().is_empty());
}

#[test]
fn send_refusals() {
    let desk = Desk::new(&[]);
    desk.start("a");
    #[cfg(feature = "codex")]
    {
        let bin = desk.sb.dir.path().join("bin");
        let plain = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bin/fake-harness");
        support::copy_executable(&plain, &bin.join("codex"));
        desk.atm(&["start", "c", "--harness", "codex"]);
    }
    // A record `atmd` has not been told about: what `atm start` leaves before it has finished.
    support::launch_scripted(&desk.sb, "x", "claude");
    let me = me().to_string();
    let long = "x".repeat(MAX_BODY + 1);
    let nobody = "@nobody-has-this-login";

    for (to, body, code, message) in [
        // The body is checked before the address.
        (
            "bad id!",
            "",
            code::INVALID_PARAMS,
            "nothing to send".to_owned(),
        ),
        (
            "bad id!",
            long.as_str(),
            code::INVALID_PARAMS,
            "message too long: 262145 bytes, limit 262144".to_owned(),
        ),
        (
            "bad id!",
            "hi",
            code::INVALID_PARAMS,
            "bad address 'bad id!'".to_owned(),
        ),
        (
            "#ci",
            "hi",
            code::REFUSED,
            "groups are not built yet".to_owned(),
        ),
        (
            nobody,
            "hi",
            code::NOT_FOUND,
            format!("no person '{nobody}'"),
        ),
        (
            "ghost",
            "hi",
            code::NOT_FOUND,
            "no agent 'ghost' is running".to_owned(),
        ),
        #[cfg(feature = "codex")]
        (
            "c",
            "hi",
            code::REFUSED,
            "c runs on codex, which cannot be messaged yet".to_owned(),
        ),
        (
            "x",
            "hi",
            code::REFUSED,
            "x is still starting; try again".to_owned(),
        ),
        (me.as_str(), "hi", code::REFUSED, "that is you".to_owned()),
    ] {
        let params = json!({"to": to, "body": body, "blocker": true});
        assert_eq!(
            desk.refusal("send", params),
            (code.to_owned(), message),
            "to {to:?}"
        );
    }
    assert_eq!(desk.stored(), []);

    // An agent cannot send to itself either: its command is refused and says why.
    let (_, reply) = desk.ask("a", "run $ATM send a hi 2>&1 ; say done");
    assert_eq!(reply.body, "done");
    assert!(
        desk.log().contains("-> 1: atm: that is you"),
        "{}",
        desk.log()
    );
    assert_eq!(desk.stored().len(), 2);
}

#[test]
fn an_agents_blocker_is_answered_on_the_same_command() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    let (_, reply) = desk.ask("a", "run $ATM send b --blocker say B knows ; say done");
    assert_eq!(reply.body, "done");
    let asked = desk.sent_by("a");
    assert!(asked.blocker);
    let log = desk.log();
    assert!(
        log.contains(&format!("-> 0: {} sent to b\nb: B knows\n", asked.id)),
        "{log}"
    );
}

#[test]
fn a_trimmed_no_reply_marker_does_not_store_a_reply_or_wake_its_sender() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    let script =
        r#"run $ATM send b "hold quiet-reply $(printf '\073') say   (no reply)  " ; say sent"#;
    assert_eq!(desk.ask("a", script).1.body, "sent");
    let asked = desk.sent_by("a");
    desk.wait_at_gate("quiet-reply");
    fs::write(desk.sb.dir.path().join("quiet-reply.release"), "").unwrap();

    // A later turn in b proves it has finished routing the first one's answer. Then flush a's inbox too.
    assert_eq!(desk.ask("b", "say b barrier").1.body, "b barrier");
    assert_eq!(desk.ask("a", "say a barrier").1.body, "a barrier");
    assert!(desk.replies_to(&asked.id).is_empty());
    let stored = desk.stored();
    assert_eq!(stored.len(), 7, "{stored:?}");
    let prompts = desk.sb.logged("text");
    assert_eq!(prompts.len(), 4, "{prompts:?}");
    assert!(prompts[1].contains("End with just (no reply) if you have nothing new for them."));
}

#[test]
fn a_marker_with_other_text_is_delivered_normally_to_an_agent() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    desk.ask("a", r#"run $ATM send b 'say Noted. (no reply)' ; say sent"#);
    let asked = desk.sent_by("a");
    until("b's answer in the store", || {
        !desk.replies_to(&asked.id).is_empty()
    });
    let reply = desk.replies_to(&asked.id).remove(0);
    assert!(reply.final_text && !reply.notice);
    assert_eq!(reply.body, "Noted. (no reply)");
    let shown = reply_line(&reply, "b");
    until("b's answer delivered to a", || desk.got().contains(&shown));
}

#[test]
fn a_marker_is_literal_final_text_to_a_person() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, reply) = desk.ask("a", "say (no reply)");
    assert_eq!(reply.reply_to, Some(sent.id));
    assert_eq!(reply.to, me());
    assert_eq!(reply.body, "(no reply)");
    assert!(reply.final_text && !reply.notice);
    assert!(!desk.sb.logged("text")[0].contains("End with just (no reply)"));
}

#[test]
fn a_marker_unblocks_waiting_agent_sends_with_a_no_answer_notice() {
    for flag in ["--blocker", "--wait"] {
        let desk = Desk::new(&[]);
        desk.start("a");
        desk.start("b");
        let script = format!("run $ATM send b {flag} 'say (no reply)' ; say done");
        assert_eq!(desk.ask("a", &script).1.body, "done");
        let asked = desk.sent_by("a");
        assert_eq!(asked.blocker, flag == "--blocker");
        let replies = desk.replies_to(&asked.id);
        assert_eq!(replies.len(), 1, "{replies:?}");
        let reply = &replies[0];
        assert!(reply.notice && !reply.final_text);
        assert_eq!(reply.body, "b's turn ended without an answer");
        let log = desk.log();
        assert!(
            log.contains(&format!("-> 1: {} sent to b\n{}\n", asked.id, reply.body)),
            "{log}"
        );
        assert_eq!(desk.ask("a", "say next").1.body, "next");
        let prompts = desk.sb.logged("text");
        assert_eq!(prompts.len(), 3, "{prompts:?}");
        if asked.blocker {
            assert!(prompts[1].contains("who is waiting for your answer"));
            assert!(!prompts[1].contains("End with just (no reply)"));
        }
    }
}

#[test]
fn reply_reaches_the_waiting_command_and_only_it() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    desk.ask("a", "run $ATM send b --blocker say B knows ; say done");
    let asked = desk.sent_by("a");
    let replies = desk.replies_to(&asked.id);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "B knows");
    assert!(
        !replies[0].blocker,
        "an answer to a blocker is urgent at delivery, not stored as one"
    );

    // Had the reply also been put in `a`'s input, it would start a turn ahead of this message.
    let (_, after) = desk.ask("a", "say after");
    assert_eq!(after.body, "after");
    let got = desk.got();
    assert!(
        !got.iter().any(|line| line.contains("in reply to")),
        "{got:?}"
    );
    assert_eq!(got.len(), 3, "{got:?}");
}

#[test]
fn wait_limit_then_the_reply_arrives_as_a_message() {
    let desk = Desk::new(&[("ATM_CORE_WAIT_LIMIT_MS", "300")]);
    desk.start("a");
    desk.start("b");
    // The two quoted words reach `b` as `work 800 ; say B late`; `a`'s own script must not split there.
    let (_, reply) = desk.ask(
        "a",
        r#"run $ATM send b --wait "work 800 ;" "say B late" ; say done"#,
    );
    assert_eq!(reply.body, "done");
    let asked = desk.sent_by("a");
    let log = desk.log();
    let told = format!(
        "-> 0: {id} sent to b\nno answer yet to {id}; any later reply will arrive as a message\n",
        id = asked.id
    );
    assert!(log.contains(&told), "{log}");

    until("b's reply", || !desk.replies_to(&asked.id).is_empty());
    let late = desk.replies_to(&asked.id).remove(0);
    assert_eq!(late.body, "B late");
    let shown = reply_line(&late, "b");
    until("the reply in a's input", || desk.got().contains(&shown));
}

#[test]
fn a_persons_wait_has_no_limit() {
    let desk = Desk::new(&[("ATM_CORE_WAIT_LIMIT_MS", "100")]);
    desk.start("a");
    let (_, reply) = desk.ask("a", "work 700 ; say slow");
    assert_eq!(reply.body, "slow");
}

#[test]
fn mutual_blockers_both_return() {
    let desk = Desk::new(&[("ATM_CORE_WAIT_LIMIT_MS", "500")]);
    desk.start("a");
    desk.start("b");
    let (_, mut from_a) = desk.open(
        "a",
        "run $ATM send b --blocker say b hears a ; say a done",
        false,
    );
    let (_, mut from_b) = desk.open(
        "b",
        "run $ATM send a --blocker say a hears b ; say b done",
        false,
    );
    // Each blocker is seen only when the other's command returns, which the limit makes happen.
    assert_eq!(answer(&mut from_a).body, "a hears b\na done");
    assert_eq!(answer(&mut from_b).body, "b hears a\nb done");
    let log = desk.log();
    assert_eq!(log.matches("no answer yet to ").count(), 2, "{log}");

    // Each blocker then gets a turn of its own, and its answer goes back as a message that answers nobody.
    for (asker, text) in [("a", "b hears a"), ("b", "a hears b")] {
        let asked = desk.sent_by(asker);
        until("the blocker's own answer", || {
            !desk.replies_to(&asked.id).is_empty()
        });
        let replies = desk.replies_to(&asked.id);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0].body, text);
        let shown = reply_line(&replies[0], &replies[0].from);
        until("the answer in the asker's input", || {
            desk.got().contains(&shown)
        });
    }
    thread::sleep(Duration::from_millis(300));
    assert_eq!(desk.stored().len(), 8, "{:?}", desk.stored());
}

#[test]
fn a_client_that_hangs_up_does_not_lose_the_reply() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    let script = r#"run timeout 0.2 $ATM send b --blocker "work 600 ;" "say B late" ; say late"#;
    let (_, reply) = desk.ask("a", script);
    assert_eq!(reply.body, "late");
    let asked = desk.sent_by("a");
    until("b's reply", || !desk.replies_to(&asked.id).is_empty());
    let late = desk.replies_to(&asked.id).remove(0);
    assert_eq!(late.body, "B late");
    let shown = reply_line(&late, "b");
    until("the reply in a's input", || desk.got().contains(&shown));
    thread::sleep(Duration::from_millis(300));
    let got = desk.got();
    assert_eq!(
        got.iter().filter(|line| **line == shown).count(),
        1,
        "{got:?}"
    );
    assert_eq!(desk.replies_to(&asked.id).len(), 1);
}

#[test]
fn a_reply_taken_for_a_client_that_has_gone_reaches_the_input() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    // The command dies at 300 ms, and `atmd` next looks for a hang-up at 500 ms. The reply comes in between:
    // it is handed to the waiting command, whose client is no longer there to be told.
    let script = r#"run timeout 0.3 $ATM send b --blocker "work 350 ;" "say B late" ; say late"#;
    let (_, reply) = desk.ask("a", script);
    assert_eq!(reply.body, "late");
    let asked = desk.sent_by("a");
    until("b's reply", || !desk.replies_to(&asked.id).is_empty());
    let late = desk.replies_to(&asked.id).remove(0);
    assert_eq!(late.body, "B late");
    let shown = reply_line(&late, "b");
    until("the reply in a's input", || desk.got().contains(&shown));
    thread::sleep(Duration::from_millis(300));
    let got = desk.got();
    assert_eq!(
        got.iter().filter(|line| **line == shown).count(),
        1,
        "{got:?}"
    );
    assert!(!desk.log().contains("b: B late"), "{}", desk.log());
}

#[test]
fn reply_to_refusals_and_the_old_method() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    assert_eq!(
        desk.refusal("reply", json!({"to": "m9", "body": "hi"})),
        (code::UNKNOWN_METHOD.to_owned(), "unknown method".to_owned())
    );
    for (params, code, message) in [
        (
            json!({"reply_to": "m9", "body": "hi"}),
            code::NOT_FOUND,
            "no message 'm9'",
        ),
        (
            json!({"to": "a", "reply_to": "m9", "body": "hi"}),
            code::INVALID_PARAMS,
            "give a NAME or --reply-to, not both",
        ),
        (
            json!({"body": "hi"}),
            code::INVALID_PARAMS,
            "give a NAME or --reply-to",
        ),
    ] {
        assert_eq!(
            desk.refusal("send", params.clone()),
            (code.to_owned(), message.to_owned()),
            "{params}"
        );
    }

    // A message between two agents is neither sent by the person nor to it.
    let (_, reply) = desk.ask("a", "run $ATM send b say hi ; say done");
    assert_eq!(reply.body, "done");
    let between = desk.sent_by("a");
    // b's final text goes to a; it lands before anything is counted.
    until("b's final text", || desk.replies_to(&between.id).len() == 1);
    assert_eq!(
        desk.refusal("send", json!({"reply_to": between.id, "body": "hi"})),
        (
            code::REFUSED.to_owned(),
            format!("{} was neither sent by you nor to you", between.id)
        )
    );

    let me = me();
    let (_, reply) = desk.ask("a", &format!("run $ATM send {me} which way? ; say done"));
    assert_eq!(reply.body, "done");
    let asked = desk
        .stored()
        .into_iter()
        .rfind(|m| m.to == me && m.reply_to.is_none());
    let asked = asked.unwrap();
    assert_eq!(
        (&asked.from, asked.body.as_str()),
        (&agent("a"), "which way?")
    );
    for (body, message) in [
        ("", "nothing to send".to_owned()),
        (
            "x".repeat(MAX_BODY + 1).as_str(),
            "message too long: 262145 bytes, limit 262144".to_owned(),
        ),
    ] {
        assert_eq!(
            desk.refusal("send", json!({"reply_to": asked.id, "body": body})),
            (code::INVALID_PARAMS.to_owned(), message)
        );
    }

    // Two messages pointing at the same id are both stored, and each is a typed message that gets an answer.
    let before = desk.stored().len();
    let mut sent = Vec::new();
    for body in ["left", "right"] {
        let one = desk
            .sb
            .call("send", json!({"reply_to": asked.id, "body": body}));
        let one: Sent = serde_json::from_value(one.unwrap()).unwrap();
        assert_eq!((one.to.as_str(), one.waiting), ("a", false));
        sent.push(one);
    }
    let replies = desk.replies_to(&asked.id);
    assert_eq!(replies.len(), 2);
    for (reply, (one, body)) in replies.iter().zip(sent.iter().zip(["left", "right"])) {
        assert_eq!(reply.id, one.id);
        assert_eq!((&reply.from, &reply.to), (&me, &agent("a")));
        assert_eq!(reply.body, body);
        assert!(!reply.blocker && !reply.notice && !reply.final_text);
        let shown = format!(
            "[{} from {me}, {}, in reply to your {}]",
            one.id,
            sent_time(reply.at),
            asked.id
        );
        until("the answer in a's input", || desk.got().contains(&shown));
        until("a's final text back", || {
            desk.replies_to(&one.id).len() == 1
        });
        let back = desk.replies_to(&one.id).remove(0);
        assert_eq!(back.body, format!("echo: {body}"));
        assert!(back.final_text && !back.notice);
    }
    assert_eq!(desk.stored().len(), before + 4);
}

#[test]
fn a_direct_reply_settles_an_addition_before_final_text() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (_, mut first) = desk.open("a", "hold replying ; say done", false);
    desk.wait_at_gate("replying");
    let (blocker, mut slipped) = desk.open(
        "a",
        "run $ATM send --reply-to $ID 'go left' ; say side",
        true,
    );
    desk.wait_queued(1);
    fs::write(desk.sb.dir.path().join("replying.release"), "").unwrap();
    let reply = answer(&mut slipped);
    assert_eq!(reply.body, "go left");
    assert!(!reply.blocker && !reply.notice && !reply.final_text);
    let final_reply = answer(&mut first);
    assert_eq!(final_reply.body, "side\ndone");
    assert!(final_reply.also_answers.is_empty());
    desk.status_when("a", |a| a.work == Work::Idle);
    assert_eq!(desk.replies_to(&blocker.id), [reply]);
    assert_eq!(desk.got().len(), 2, "{:?}", desk.got());
}

#[test]
fn a_same_sender_blocker_adds_to_the_turn_but_a_different_sender_gets_a_reply() {
    for (same_sender, wait) in [(true, false), (true, true), (false, true)] {
        let desk = Desk::new(&[]);
        desk.start("a");
        desk.atm(&["person", "add", "visitor", "--reach", "a"]);
        let (starter, mut first) = desk.open("a", "hold followup ; say done", false);
        desk.wait_at_gate("followup");
        let mut params = json!({"to": "a", "body": "say side", "blocker": true, "wait": wait});
        if !same_sender {
            params["as"] = json!("@visitor");
        }
        let (sent, other) = if wait {
            let (sent, lines) = desk.open_send(params);
            (sent, Some(lines))
        } else {
            let sent: Sent = serde_json::from_value(desk.sb.call("send", params).unwrap()).unwrap();
            assert!(!sent.waiting);
            (sent, None)
        };
        desk.wait_queued(1);
        fs::write(desk.sb.dir.path().join("followup.release"), "").unwrap();
        let reply = answer(&mut first);
        assert_eq!(reply.body, "side\ndone");
        assert_eq!(reply.reply_to, Some(starter.id));
        assert!(reply.final_text && !reply.notice);
        let second = other.map(|mut lines| answer(&mut lines));
        desk.status_when("a", |a| a.work == Work::Idle);

        let got = desk.got();
        if same_sender {
            assert_eq!(got.len(), 2, "{got:?}");
            assert!(
                got[1].contains("covers both")
                    && got[1].contains("Neither case needs a separate reply"),
                "{got:?}"
            );
            assert_eq!(reply.also_answers, [sent.id]);
            if wait {
                assert_eq!(second.as_ref(), Some(&reply));
            }
            let stored = desk.stored();
            assert_eq!(stored.len(), 3, "{stored:?}");
            assert_eq!(stored.last(), Some(&reply));
        } else {
            assert_eq!(got.len(), 3, "{got:?}");
            assert!(
                got[1].contains("who cannot go on until you answer. Answer now"),
                "{got:?}"
            );
            assert!(
                got[2].contains("who is still waiting for an answer to this"),
                "{got:?}"
            );
            assert!(reply.also_answers.is_empty());
            let second = second.unwrap();
            assert_eq!(second.to.to_string(), "@visitor");
            assert_eq!(second.reply_to, Some(sent.id));
            assert_eq!(second.body, "side");
        }
    }
}

#[test]
fn two_same_sender_additions_survive_a_daemon_restart_and_share_one_answer() {
    let mut desk = Desk::new(&[]);
    desk.start("a");
    // The harness takes the second message at the first gap, but won't take the third before atmd restarts.
    let (starter, _) = desk.open("a", "hold first-gap ; hold second-gap ; say done", false);
    desk.wait_at_gate("first-gap");
    let (second, _) = desk.open("a", "say second", true);
    desk.wait_queued(1);
    fs::write(desk.sb.dir.path().join("first-gap.release"), "").unwrap();
    desk.wait_at_gate("second-gap");
    let (third, _) = desk.open("a", "say third", true);
    desk.wait_queued(2);
    desk.restart();
    let id = starter.id.to_string();
    desk.status_when(
        "a",
        |a| matches!(&a.work, Work::Working { message: Some(active), .. } if active == &id),
    );
    fs::write(desk.sb.dir.path().join("second-gap.release"), "").unwrap();
    desk.status_when("a", |a| a.work == Work::Idle);

    let got = desk.got();
    assert_eq!(got.len(), 3, "{got:?}");
    for line in &got[1..] {
        assert!(
            line.contains(&format!("adding to {}", starter.id)),
            "{got:?}"
        );
        assert!(
            line.contains("Neither case needs a separate reply"),
            "{got:?}"
        );
    }
    let stored = desk.stored();
    assert_eq!(stored.len(), 4, "{stored:?}");
    let reply = stored.last().unwrap();
    assert_eq!(reply.body, "second\nthird\ndone");
    assert!(reply.final_text && !reply.notice);
    assert_eq!(reply.reply_to, Some(starter.id));
    assert_eq!(reply.also_answers, [second.id, third.id]);
}

#[test]
fn an_addition_taken_after_the_turn_answers_only_its_own_message() {
    let desk = Desk::new(&[]);
    desk.start("a");
    // Unlike a tool gap, the end of thinking leaves the queued input for the next turn.
    let (starter, mut first) = desk.open("a", "think late ; say first", false);
    desk.wait_at_gate("late");
    let (sent, mut second) = desk.open("a", "say second", true);
    desk.wait_queued(1);
    fs::write(desk.sb.dir.path().join("late.release"), "").unwrap();
    let early = answer(&mut first);
    let late = answer(&mut second);
    assert_eq!(early.body, "first");
    assert_eq!(early.reply_to, Some(starter.id));
    assert!(early.also_answers.is_empty());
    assert_eq!(late.body, "second");
    assert_eq!(late.reply_to, Some(sent.id));
    let got = desk.got();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got[1].contains("If this starts a new turn, answer only this message"),
        "{got:?}"
    );
}

#[test]
fn an_empty_final_notice_does_not_settle_an_addition() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (starter, mut first) = desk.open("a", "hold empty", false);
    desk.wait_at_gate("empty");
    let (sent, mut second) = desk.open("a", "tool Bash no final text", true);
    desk.wait_queued(1);
    fs::write(desk.sb.dir.path().join("empty.release"), "").unwrap();
    let notice = answer(&mut first);
    assert_eq!(notice.reply_to, Some(starter.id));
    assert!(notice.notice && notice.also_answers.is_empty());
    assert_eq!(answer(&mut second).reply_to, Some(sent.id));
    let got = desk.got();
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(
        got[2].contains("who is still waiting for an answer to this"),
        "{got:?}"
    );
}

#[test]
fn a_marker_settles_only_its_own_senders_grouped_additions() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    let script = r#"run $ATM send a "hold grouped-marker $(printf '\073') say (no reply)" ; run $ATM send a --blocker 'tool Bash addition' ; say sender done"#;
    let (_, mut sender) = desk.open("b", script, false);
    desk.wait_at_gate("grouped-marker");
    desk.wait_queued(1);
    let (different_sender, mut other) = desk.open("a", "tool Bash separate request", true);
    desk.wait_queued(2);
    fs::write(desk.sb.dir.path().join("grouped-marker.release"), "").unwrap();
    assert_eq!(answer(&mut sender).body, "sender done");
    let other_reply = answer(&mut other);
    assert_eq!(other_reply.reply_to, Some(different_sender.id));
    assert_eq!(other_reply.to, me());
    assert!(other_reply.notice && other_reply.also_answers.is_empty());

    let stored = desk.stored();
    let asks: Vec<_> = stored
        .iter()
        .filter(|m| m.from == agent("b") && m.to == agent("a"))
        .collect();
    assert_eq!(asks.len(), 2, "{stored:?}");
    assert!(!asks[0].blocker && asks[1].blocker);
    let replies = desk.replies_to(&asks[0].id);
    assert_eq!(replies.len(), 1, "{stored:?}");
    let reply = &replies[0];
    assert_eq!(reply.to, agent("b"));
    assert_eq!(reply.also_answers, [asks[1].id]);
    assert!(reply.notice && !reply.final_text);
    assert_eq!(reply.body, "a's turn ended without an answer");
    assert!(desk.replies_to(&asks[1].id).is_empty());
    let log = desk.log();
    assert!(
        log.contains(&format!("-> 1: {} sent to a\n{}\n", asks[1].id, reply.body)),
        "{log}"
    );
    let got = desk.got();
    assert_eq!(got.len(), 5, "{got:?}");
    assert!(
        got[2].contains(&format!("adding to {}", asks[0].id)),
        "{got:?}"
    );
}

#[test]
fn a_person_gets_the_final_text_after_a_mid_turn_reply() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, progress) = desk.ask("a", "run $ATM send --reply-to $ID progress ; say final");
    assert_eq!(progress.body, "progress");
    assert!(!progress.final_text);

    // The next ordinary turn can only answer after the first turn has finished routing its answer.
    assert_eq!(desk.ask("a", "say next").1.body, "next");
    let replies = desk.replies_to(&sent.id);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0], progress);
    let final_reply = &replies[1];
    assert_eq!((&final_reply.from, &final_reply.to), (&agent("a"), &me()));
    assert_eq!(final_reply.body, "final");
    assert!(final_reply.final_text && !final_reply.notice);
}

#[test]
fn a_final_after_replying_to_an_agent_starter_still_answers_its_addition() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    // Shell quoting keeps a's script intact: the fake splits its own steps at literal " ; ".
    let starter = r#""hold agent-turn $(printf '\073') run \$ATM send --reply-to \$ID progress $(printf '\073') say final""#;
    let (_, mut sender) = desk.open(
        "b",
        &format!("run $ATM send a {starter} ; hold send-addition ; run $ATM send a --blocker 'say addition' ; say sender done"),
        false,
    );
    desk.wait_at_gate("agent-turn");
    fs::write(desk.sb.dir.path().join("send-addition.release"), "").unwrap();
    desk.wait_queued(1);
    fs::write(desk.sb.dir.path().join("agent-turn.release"), "").unwrap();
    assert_eq!(answer(&mut sender).body, "sender done");

    let stored = desk.stored();
    let asks: Vec<_> = stored
        .iter()
        .filter(|m| m.from == agent("b") && m.to == agent("a") && m.reply_to.is_none())
        .collect();
    assert_eq!(asks.len(), 2, "{stored:?}");
    let replies: Vec<_> = stored
        .iter()
        .filter(|m| m.from == agent("a") && m.to == agent("b"))
        .collect();
    assert_eq!(replies.len(), 2, "{stored:?}");
    assert_eq!(replies[0].reply_to, Some(asks[0].id));
    assert_eq!(replies[0].body, "progress");
    assert!(!replies[0].final_text);
    assert_eq!(replies[1].reply_to, Some(asks[1].id));
    assert_eq!(replies[1].body, "addition\nfinal");
    assert!(replies[1].final_text && !replies[1].notice);
    assert!(desk
        .got()
        .iter()
        .any(|line| line.contains(&format!("adding to {}", asks[0].id))));
}

#[test]
fn an_empty_final_notifies_only_if_no_reply_was_sent() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, progress) = desk.ask("a", "run $ATM send --reply-to $ID progress");
    assert_eq!(progress.body, "progress");
    assert!(!progress.final_text && !progress.notice);

    // The next turn can't finish before atmd has processed the empty final from the first.
    let (empty, notice) = desk.ask("a", "tool Bash no final text");
    assert_eq!(desk.replies_to(&sent.id), [progress]);
    assert_eq!(notice.reply_to, Some(empty.id));
    assert!(notice.notice);
    assert_eq!(notice.body, "a's turn ended without an answer");
}

#[test]
fn a_second_answer_is_not_lost_to_a_command_that_already_returned() {
    let desk = Desk::new(&[]);
    desk.start("a");
    desk.start("b");
    // b's script, written so a's shell passes it on whole: `\$` keeps b's variables for b, and the fake splits a
    // script at " ; ", so b's separators come from printf.
    let twice = r#""run \$ATM send --reply-to \$ID one $(printf '\073') run \$ATM send --reply-to \$ID two $(printf '\073') say said""#;
    let (_, reply) = desk.ask(
        "a",
        &format!("run $ATM send b --blocker {twice} ; say done"),
    );
    assert_eq!(reply.body, "done");
    let asked = desk.sent_by("a");
    let log = desk.log();
    assert!(
        log.contains(&format!("-> 0: {} sent to b\nb: one\n", asked.id)),
        "{log}"
    );
    // a can finish its turn after the first answer, while b is still sending the second.
    until("both answers in history", || {
        desk.replies_to(&asked.id).len() >= 2
    });
    // The second answer reaches a's input as a message.
    let answers = desk.replies_to(&asked.id);
    assert_eq!(
        answers.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
        ["one", "two"]
    );
    let shown = format!(
        "[{} from b, {}, in reply to your {}. What you say at the end of this turn is sent to b. \
         End with just (no reply) if you have nothing new for them.]",
        answers[1].id,
        sent_time(answers[1].at),
        asked.id
    );
    until("the second answer in a's input", || {
        desk.got().contains(&shown)
    });
}

#[test]
fn quiet_is_only_for_agents() {
    let desk = Desk::new(&[]);
    let refused = (
        code::REFUSED.to_owned(),
        "only a running agent can ask for quiet".to_owned(),
    );
    assert_eq!(desk.refusal("quiet", json!({"for_ms": 1000})), refused);
    assert_eq!(desk.refusal("quiet", json!({})), refused);
}

#[test]
fn quiet_holds_a_blocker_end_to_end() {
    let timeout = Duration::from_millis(400);
    let desk = Desk::new(&[("ATM_CORE_BLOCKER_TIMEOUT_MS", "400")]);
    desk.start("a");
    let (_, mut first) = desk.open("a", "run $ATM quiet 1h ; work 1500 ; say done", false);
    until("a to ask for quiet", || {
        desk.log()
            .contains("-> 0: quiet for 1h, or until this turn ends\n")
    });
    let asked = Instant::now();
    let (blocker, mut slipped) = desk.open("a", "say side", true);
    // The fake reports a line `queued` when it reads it, while its `work` is still running.
    let suffix = format!("-{:012x}", blocker.id.number());
    let output = desk.sb.paths.output(&agent_id("a"));
    until("the blocker to be written", || {
        fs::read_to_string(&output).unwrap().lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["state"] == "queued"
                    && event["command_uuid"]
                        .as_str()
                        .is_some_and(|marker| marker.ends_with(&suffix))
            })
        })
    });
    let held = asked.elapsed();
    assert!(held >= timeout - Duration::from_millis(20), "{held:?}");
    let reply = answer(&mut first);
    assert_eq!(reply.body, "side\ndone");
    assert_eq!(answer(&mut slipped), reply);
}

#[test]
fn stopping_an_agent_tells_waiting_senders() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, mut lines) = desk.open("a", "work 5000 ; say never", false);
    until("a's turn", || desk.got().len() == 1);
    desk.atm(&["stop", "a"]);
    let notice = answer(&mut lines);
    assert!(notice.notice);
    assert_eq!(notice.body, "a stopped before answering");
    assert_eq!(notice.reply_to, Some(sent.id));
    assert_eq!((&notice.from, &notice.to), (&agent("a"), &me()));
    assert_eq!(desk.stored().len(), 2);
}

#[test]
fn an_agent_that_dies_tells_waiting_senders() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let (sent, mut lines) = desk.open("a", "die", true);
    let notice = answer(&mut lines);
    // Stored as nobody typed --blocker; urgent at delivery because it answers one.
    assert!(notice.notice && !notice.blocker);
    assert_eq!(notice.body, "a stopped before answering");
    assert_eq!(notice.reply_to, Some(sent.id));
    until("a's record to go", || {
        !desk.sb.paths.record(&agent_id("a")).exists()
    });
    assert_eq!(
        desk.refusal("send", json!({"to": "a", "body": "hi"})),
        (
            code::NOT_FOUND.to_owned(),
            "no agent 'a' is running".to_owned()
        )
    );
}

#[test]
fn messages_do_not_reach_the_next_run_with_the_same_id() {
    let desk = Desk::new(&[]);
    desk.start("a");
    let running = desk.post("a", "gate stopping ; say never");
    until("a's turn to enter the gate", || {
        desk.sb.dir.path().join("stopping.entered").exists()
    });
    let waiting = desk.post("a", "say waiting");
    desk.atm(&["stop", "a"]);
    let replies = desk.replies_to(&running.id);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(replies[0].notice);
    assert_eq!(
        replies[0].body,
        format!("a stopped before answering: {}, {}", running.id, waiting.id)
    );

    desk.start("a");
    let (fresh, reply) = desk.ask("a", "say fresh");
    assert_eq!(reply.body, "fresh");
    // One line for the turn the first run took and one for this: nothing for the message that was waiting.
    assert_eq!(desk.got().len(), 2, "{:?}", desk.got());
    assert_eq!(desk.stored().len(), 5);
    assert_eq!(desk.replies_to(&fresh.id), [reply]);
    assert!(desk.replies_to(&waiting.id).is_empty());
}

#[test]
fn restart_mid_turn_keeps_everything() {
    let mut desk = Desk::new(&[]);
    desk.start("a");
    let sent = desk.post("a", "work 1500 ; say late");
    until("a's turn", || desk.got().len() == 1);
    desk.restart();
    let queued = desk.post("a", "say queued");
    until("the answers", || desk.stored().len() == 4);
    thread::sleep(Duration::from_millis(1200));

    let stored = desk.stored();
    assert_eq!(stored.len(), 4, "{stored:?}");
    for (id, body) in [(&sent.id, "late"), (&queued.id, "queued")] {
        let replies = desk.replies_to(id);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0].body, body);
        assert!(!replies[0].notice);
    }
    assert_eq!(desk.got().len(), 2, "{:?}", desk.got());
    let (_, reply) = desk.ask("a", "say still here");
    assert_eq!(reply.body, "still here");
}

#[cfg(feature = "codex")]
#[test]
fn codex_cannot_be_messaged() {
    let desk = Desk::new(&[]);
    let bin = desk.sb.dir.path().join("bin");
    let plain = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bin/fake-harness");
    support::copy_executable(&plain, &bin.join("codex"));
    desk.atm(&["start", "c", "--harness", "codex"]);
    assert_eq!(
        desk.refusal("send", json!({"to": "c", "body": "hi", "wait": true})),
        (
            code::REFUSED.to_owned(),
            "c runs on codex, which cannot be messaged yet".to_owned()
        )
    );
    assert_eq!(
        desk.refusal("send.fyi", json!({"to": "c", "body": "hi", "fyi": true})),
        (
            code::REFUSED.to_owned(),
            "c runs on codex, which cannot be messaged yet".to_owned(),
        )
    );
    assert_eq!(desk.stored(), []);
    // It starts and stops as before, with no delivery state of its own.
    assert!(!desk.sb.paths.delivery(&agent_id("c")).exists());
    desk.atm(&["stop", "c"]);
    assert!(!desk.sb.paths.record(&agent_id("c")).exists());
}
