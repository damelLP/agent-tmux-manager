use super::*;

// Captured: freehand 0.1.5, 2026-12-11, from a fresh `FREEHAND_HOME` with no login: every line Freehand wrote, in
// order. The opening, a refused prompt `p1`, a cancel `c1` with nothing running, a prompt `p2` naming no session,
// a second opening, two parse errors (a line cut short, then an empty one), and a session refused for its folder.
const NO_LOGIN: &str = include_str!("../tests/fixtures/no-login.jsonl");

// From freehand 0.1.5's acp.py, UNVERIFIED: not yet run with a login. To be replaced by captured lines.
const SESSION: &str = "20261211-175313-4c2993";
const THOUGHT: &str = r#"{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "20261211-175313-4c2993", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Listing the folder"}}}}"#;
const TOOL: &str = r#"{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "20261211-175313-4c2993", "update": {"sessionUpdate": "tool_call", "toolCallId": "0f8c", "title": "bash", "kind": "execute", "status": "in_progress", "rawInput": {"command": "ls"}}}}"#;
const TOOL_DONE: &str = r#"{"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "20261211-175313-4c2993", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "0f8c", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "a.txt\n"}}]}}}"#;
const END: &str = r#"{"jsonrpc": "2.0", "id": "p1", "result": {"stopReason": "end_turn"}}"#;
const CANCELLED: &str = r#"{"jsonrpc": "2.0", "id": "p1", "result": {"stopReason": "cancelled"}}"#;
const FAILED: &str = r#"{"jsonrpc": "2.0", "id": "p1", "error": {"code": -32603, "message": "The Freehand turn failed or reached a usage limit."}}"#;
const BUSY: &str = r#"{"jsonrpc": "2.0", "id": "p2", "error": {"code": -32000, "message": "A prompt is already running in this session."}}"#;

fn chunk(text: &str) -> String {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": SESSION, "update":
        {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
    .to_string()
}

fn no_login() -> Vec<&'static str> {
    NO_LOGIN.lines().collect()
}

/// A dialect whose session is open, as after the captured opening.
fn opened() -> Freehand {
    let mut freehand = Freehand::default();
    for line in &no_login()[..2] {
        assert!(freehand.read(line).is_empty());
    }
    assert!(freehand.opened());
    freehand
}

fn written(freehand: &mut Freehand, marker: &str) {
    freehand.enqueued(marker);
}

fn taken(marker: &str) -> Event {
    Event::Taken {
        marker: marker.into(),
    }
}

fn answered(text: &str, error: Option<&str>) -> Event {
    Event::Answered {
        text: text.into(),
        error: error.map(str::to_owned),
    }
}

fn parsed(lines: &str) -> Vec<Value> {
    lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn the_command_line_ends_with_acp() {
    // No model given: the default one, so a seat does not follow whatever Freehand's own settings name.
    assert_eq!(DEFAULT_MODEL, "gpt-6.2-astra");
    assert_eq!(
        argv(None, None, &[]),
        ["freehand", "--model", DEFAULT_MODEL, "acp"]
    );
    assert_eq!(
        argv(None, Some("low"), &[]),
        [
            "freehand",
            "--model",
            DEFAULT_MODEL,
            "--effort",
            "low",
            "acp"
        ]
    );
    assert_eq!(
        argv(Some("m"), Some("high"), &["--provider".into(), "x".into()]),
        [
            "freehand",
            "--model",
            "m",
            "--effort",
            "high",
            "--provider",
            "x",
            "acp"
        ]
    );
}

#[test]
fn the_opening_is_the_two_lines_captured() {
    let freehand = Freehand::default();
    assert!(!freehand.opened());
    let opening = freehand.open(Path::new("/work/dir"));
    assert!(opening.ends_with('\n'));
    assert_eq!(
        parsed(&opening),
        [
            json!({"jsonrpc":"2.0","id":"atm-init","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
            json!({"jsonrpc":"2.0","id":"atm-session","method":"session/new","params":{"cwd":"/work/dir","mcpServers":[]}}),
        ]
    );
}

#[test]
fn a_run_with_no_login_refuses_each_prompt_with_freehands_reason() {
    let lines = no_login();
    let mut freehand = Freehand::default();
    assert!(freehand.read(lines[0]).is_empty());
    assert!(!freehand.opened(), "initialize alone opens nothing");
    assert!(freehand.read(lines[1]).is_empty());
    assert!(freehand.opened());
    let prompt = freehand.line("p1", "hello\n\"there\"", false);
    assert_eq!(
        parsed(&prompt),
        [
            json!({"jsonrpc":"2.0","id":"p1","method":"session/prompt","params":{
            "sessionId": SESSION, "prompt":[{"type":"text","text":"hello\n\"there\""}]}})
        ]
    );
    written(&mut freehand, "p1");
    assert_eq!(
        freehand.read(lines[2]),
        [Event::Refused {
            marker: "p1".into(),
            why: "Authentication required. Run `freehand login` in a terminal first.".into(),
        }]
    );
    assert_eq!(
        parsed(&freehand.interrupt("c1")),
        [
            json!({"jsonrpc":"2.0","id":"cancel:c1","method":"session/cancel","params":{"sessionId": SESSION}})
        ]
    );
    assert_eq!(
        freehand.read(lines[3]),
        [Event::Interrupt {
            marker: "c1".into(),
            error: None,
        }]
    );
    written(&mut freehand, "p2");
    assert_eq!(
        freehand.read(lines[4]),
        [Event::Refused {
            marker: "p2".into(),
            why: "sessionId must be a nonempty string.".into(),
        }]
    );
    // The opening written again, the parse errors and a refused session change nothing.
    for line in &lines[5..] {
        assert!(freehand.read(line).is_empty(), "{line}");
    }
    assert_eq!(lines.len(), 10);
    assert!(freehand.line("p3", "x", false).contains(SESSION));
    // A prompt nobody wrote is not refused twice.
    assert!(freehand.read(lines[2]).is_empty());
}

#[test]
fn a_session_freehand_would_not_open_refuses_messages_with_its_reason() {
    let lines = no_login();
    let mut freehand = Freehand::default();
    assert!(freehand.read(lines[9]).is_empty());
    assert!(freehand.opened(), "messages are not left waiting");
    let prompt = freehand.line("p2", "x", false);
    assert_eq!(parsed(&prompt)[0]["params"]["sessionId"], "");
    written(&mut freehand, "p2");
    assert_eq!(
        freehand.read(lines[4]),
        [Event::Refused {
            marker: "p2".into(),
            why: "freehand opened no session: cwd must be an existing absolute directory.".into(),
        }]
    );
    // A session that opens after all (the opening written again) is used.
    assert!(freehand.read(lines[1]).is_empty());
    assert!(freehand.line("p3", "x", false).contains(SESSION));
}

#[test]
fn a_turn_is_taken_at_its_first_output_and_answered_with_the_text_after_its_last_tool() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(THOUGHT), [taken("p1")]);
    assert!(freehand.read(&chunk("I'll look.")).is_empty());
    assert!(freehand.read(TOOL).is_empty());
    assert!(freehand.read(TOOL_DONE).is_empty());
    assert!(freehand.read(&chunk("One file: ")).is_empty());
    assert!(freehand.read(&chunk("a.txt")).is_empty());
    assert_eq!(freehand.read(END), [answered("One file: a.txt", None)]);
    // The next turn starts clean.
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(&chunk("Again.")), [taken("p1")]);
    assert_eq!(freehand.read(END), [answered("Again.", None)]);
    assert!(freehand.read(END).is_empty());
}

#[test]
fn a_turn_with_no_output_is_taken_when_it_ends() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(END), [taken("p1"), answered("", None)]);
    written(&mut freehand, "p1");
    assert_eq!(
        freehand.read(FAILED),
        [
            taken("p1"),
            answered(
                "",
                Some("The Freehand turn failed or reached a usage limit.")
            )
        ]
    );
}

#[test]
fn a_cancelled_turn_ends_aborted_and_a_failed_one_with_freehands_error() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(&chunk("Half an ans")), [taken("p1")]);
    assert_eq!(
        freehand.read(CANCELLED),
        [answered("Half an ans", Some(harness::ABORTED))]
    );
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(THOUGHT), [taken("p1")]);
    assert_eq!(
        freehand.read(FAILED),
        [answered(
            "",
            Some("The Freehand turn failed or reached a usage limit.")
        )]
    );
    for (reason, error) in [("refusal", "refusal"), ("max_tokens", "max_tokens")] {
        written(&mut freehand, "p1");
        let end = END.replace("end_turn", reason);
        assert_eq!(
            freehand.read(&end),
            [taken("p1"), answered("", Some(error))]
        );
    }
    // A turn that failed before it showed anything is a failed turn all the same: its message was recorded.
    written(&mut freehand, "p1");
    assert_eq!(
        freehand.read(FAILED),
        [
            taken("p1"),
            answered(
                "",
                Some("The Freehand turn failed or reached a usage limit.")
            )
        ]
    );
}

#[test]
fn a_prompt_freehand_could_not_start_is_refused_so_that_it_is_tried_again() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    let not_started = FAILED.replace(
        "The Freehand turn failed or reached a usage limit.",
        "Freehand could not complete the request.",
    );
    assert_ne!(not_started, FAILED);
    assert_eq!(
        freehand.read(&not_started),
        [Event::Refused {
            marker: "p1".into(),
            why: "Freehand could not complete the request.".into()
        }]
    );
    // Once the turn has shown something it has started, whatever the error says.
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(&chunk("Half")), [taken("p1")]);
    assert_eq!(
        freehand.read(&not_started),
        [answered(
            "Half",
            Some("Freehand could not complete the request.")
        )]
    );
}

#[test]
fn a_prompt_refused_while_a_turn_runs_leaves_the_turn_alone() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(&chunk("Working")), [taken("p1")]);
    written(&mut freehand, "p2");
    assert_eq!(
        freehand.read(BUSY),
        [Event::Refused {
            marker: "p2".into(),
            why: "A prompt is already running in this session.".into(),
        }]
    );
    assert_eq!(freehand.read(END), [answered("Working", None)]);
}

#[test]
fn a_replayed_or_withdrawn_prompt_is_one_turn_or_none() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    written(&mut freehand, "p1");
    assert_eq!(freehand.read(&chunk("Once")), [taken("p1")]);
    assert_eq!(freehand.read(END), [answered("Once", None)]);
    assert!(freehand.read(&chunk("stray")).is_empty(), "no second turn");
    written(&mut freehand, "p2");
    freehand.dropped("p2");
    assert!(freehand.read(&chunk("stray")).is_empty());
}

#[test]
fn another_sessions_output_is_not_this_conversations() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    let other = chunk("Other").replace(SESSION, "20261211-175316-ccf165");
    assert!(freehand.read(&other).is_empty());
    assert_eq!(freehand.read(&chunk("Mine")), [taken("p1")]);
    assert_eq!(freehand.read(END), [answered("Mine", None)]);
}

#[test]
fn save_and_restore_keep_the_session_and_the_open_turn() {
    let mut original = opened();
    written(&mut original, "p1");
    assert_eq!(original.read(&chunk("So ")), [taken("p1")]);
    let mut restored = Freehand::default();
    restored.restore(&original.save());
    assert!(restored.opened());
    assert!(restored.read(&chunk("far")).is_empty());
    assert_eq!(restored.read(END), [answered("So far", None)]);
    assert!(restored.line("p2", "x", false).contains(SESSION));
    // An older, doubly encoded checkpoint reads the same.
    let mut wrapped = Freehand::default();
    wrapped.restore(&Value::String(original.save().to_string()));
    assert_eq!(wrapped.read(END), [answered("So ", None)]);
}

#[test]
fn lines_that_are_not_freehands_protocol_mean_nothing() {
    let mut freehand = opened();
    written(&mut freehand, "p1");
    for line in [
        "",
        "not json",
        "[]",
        "7",
        r#"{"jsonrpc":"2.0","method":"other/thing","params":{}}"#,
    ] {
        assert!(freehand.read(line).is_empty(), "{line}");
    }
    assert!(!freehand.mid_turn());
}
