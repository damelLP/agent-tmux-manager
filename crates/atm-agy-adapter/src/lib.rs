//! agy: the long-lived headless command line and its stream-json dialect.

use std::collections::VecDeque;
use std::path::Path;

use atm_core::harness::{
    command_label, label, snapshot, AckMode, Commands, Dialect, Event, QueueTrack, Steps,
    ToolBodyDialect, WritePolicy,
};
use atm_core::step::StepKind;
use serde_json::{json, Map, Value};

/// The long-lived headless command line: program first, `extra` last.
pub fn argv(model: Option<&str>, effort: Option<&str>, extra: &[String]) -> Vec<String> {
    // Captured: agy 1.5.22, 2026-12-02, real run (own session, stdin a FIFO held read-write,
    // gemini-4-hydrogen-low). Stream-json input without `-p` stays up before any input and
    // between turns; `-p` takes the prompt as its value and would swallow the next flag.
    // Captured: agy 1.5.23, 2026-12-03. `--dangerously-skip-permissions` runs tools without asking: every agent
    // runs in a box, and the box decides what it may touch *(owner, 3 Dec)*.
    let base = [
        "agy",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--dangerously-skip-permissions",
    ];
    let model_args = model.map(|m| ["--model".into(), m.into()]);
    // Captured: agy 1.5.24, 2026-12-05, `--help` and `--effort high --version`.
    let effort_args = effort.map(|e| ["--effort".into(), e.into()]);
    base.iter()
        .map(|s| s.to_string())
        .chain(model_args.into_iter().flatten())
        .chain(effort_args.into_iter().flatten())
        .chain(extra.iter().cloned())
        .collect()
}

/// CLI flags for a seat's isolated skill workspace folder (`<dir>/.agents/skills/<name>`).
pub fn seat_args(skills_workspace: Option<&Path>) -> Vec<String> {
    // Captured: agy 1.5.22, 2026-12-03. `--add-dir <dir>` extends workspace skill discovery to
    // `<dir>/.agents/skills/<skill>/SKILL.md` (following symlinks). `--settings` rejects
    // `mcpServers`, so MCP servers load from the overlaid `~/.gemini/config/mcp_config.json` and
    // `permissions.allow` entries are merged separately so only one `--settings` flag is passed.
    match skills_workspace {
        Some(dir) => vec!["--add-dir".to_owned(), dir.to_string_lossy().into_owned()],
        None => Vec::new(),
    }
}

/// Add ATM's existing paths to agy's own tool sandbox. A seat's MCP permissions join the
/// caller's settings, since agy takes only one `--settings` flag.
pub fn launch_args(
    atm_dir: Option<&Path>,
    socket_dir: &Path,
    seat: &[String],
    allow: &[String],
    args: &[String],
) -> Result<Vec<String>, String> {
    let mut own = Vec::new();
    for folder in atm_dir.into_iter().chain([socket_dir]) {
        own.extend([
            "--add-dir".to_owned(),
            folder.to_string_lossy().into_owned(),
        ]);
    }
    own.extend_from_slice(seat);
    if allow.is_empty() {
        own.extend_from_slice(args);
        return Ok(own);
    }
    let (settings, rest) = take_settings(args)?;
    own.extend([
        "--settings".to_owned(),
        with_allowed(settings, allow)?.to_string(),
    ]);
    own.extend(rest);
    Ok(own)
}

/// Split one `--settings <json>` or `--settings=<json>` out of `args`; `{}` if there is none.
fn take_settings(args: &[String]) -> Result<(Value, Vec<String>), String> {
    let mut settings = None;
    let mut rest = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let given = match word.strip_prefix("--settings") {
            Some("") => Some(
                words
                    .next()
                    .map(String::as_str)
                    .ok_or_else(|| "--settings needs a value".to_owned())?,
            ),
            Some(value) => value.strip_prefix('='),
            None => None,
        };
        let Some(given) = given else {
            rest.push(word.clone());
            continue;
        };
        if settings.is_some() {
            return Err("agy takes one --settings".to_owned());
        }
        let parsed = serde_json::from_str(given).map_err(|error| format!("--settings: {error}"))?;
        settings = Some(parsed);
    }
    Ok((settings.unwrap_or_else(|| Value::Object(Map::new())), rest))
}

/// Append seat entries once, after the caller's own `permissions.allow` entries.
fn with_allowed(mut settings: Value, allow: &[String]) -> Result<Value, String> {
    let not = |what: &str| format!("--settings: {what}");
    let list = settings
        .as_object_mut()
        .ok_or_else(|| not("not a JSON object"))?
        .entry("permissions")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| not("permissions is not an object"))?
        .entry("allow")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| not("permissions.allow is not a list"))?;
    for entry in allow {
        let entry = Value::String(entry.clone());
        if !list.contains(&entry) {
            list.push(entry);
        }
    }
    Ok(settings)
}

/// What agy's stream-json lines mean to atmd.
#[derive(Default)]
pub struct Agy {
    pending: VecDeque<String>,
    last_step: Option<u64>,
    response: Option<(u64, String)>,
    steps: Steps,
    /// Restored from a state saved before steps were reported: the run's earlier steps were never counted, so a
    /// result cannot name its call's number.
    uncounted: bool,
}

impl QueueTrack for Agy {
    fn enqueued(&mut self, marker: &str) {
        self.pending.push_back(marker.to_owned());
    }

    fn dropped(&mut self, marker: &str) {
        if let Some(index) = self.pending.iter().rposition(|pending| pending == marker) {
            self.pending.remove(index);
        }
    }
}

impl Dialect for Agy {
    // Captured: agy 1.5.22, 2026-12-02. No receipt or echoed id. Each valid input
    // starts its own turn in write order, even if it arrives while agy is busy.
    fn ack_mode(&mut self) -> AckMode<'_> {
        AckMode::Queue(self)
    }

    fn write_policy(&self) -> WritePolicy {
        WritePolicy::HoldUncertain
    }

    fn line(&self, _marker: &str, text: &str, _busy: bool) -> String {
        format!("{}\n", json!({"event":"user","message":{"content":text}}))
    }

    // Captured: agy 1.5.25, 2026-12-05 (headless-commands report). A bare `/compact` compacts and answers "";
    // `/compact <text>` compacts and then runs the text as a prompt. `/clear`, `/model` and `/effort` answer ERROR
    // and agy exits with code 2.
    fn commands(&self) -> Commands {
        Commands::Only(&["/compact"])
    }

    fn tool_bodies(&self) -> Option<&dyn ToolBodyDialect> {
        Some(self)
    }

    fn read(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str(line) else {
            return Vec::new();
        };
        self.event(&value).into_iter().collect()
    }

    fn save(&self) -> Value {
        json!([
            self.pending,
            self.last_step,
            self.response,
            self.steps,
            self.uncounted
        ])
    }

    fn restore(&mut self, saved: &Value) {
        let saved = snapshot(saved);
        if let Ok(state) = serde_json::from_value(saved.as_ref().clone()) {
            (
                self.pending,
                self.last_step,
                self.response,
                self.steps,
                self.uncounted,
            ) = state;
        } else if let Ok(state) = serde_json::from_value(saved.into_owned()) {
            // Saved before steps were reported.
            (self.pending, self.last_step, self.response) = state;
            self.uncounted = true;
        }
    }
}

impl ToolBodyDialect for Agy {
    fn body(&self, line: &str, nth: usize) -> Option<String> {
        let value = &serde_json::from_str::<Value>(line).ok()?;
        let step = &value["step_update"];
        let (_, body) = tool_end(step).filter(|_| step["step_type"] == "tool" && nth == 0)?;
        Some(body.to_owned())
    }
}

impl Agy {
    // Captured: agy 1.5.22, 2026-12-02. One user_input step starts a turn. The
    // result joins all its responses; only the last agent_response step is the verdict.
    fn event(&mut self, value: &Value) -> Option<Event> {
        match value["event"].as_str()? {
            "step_update" => {
                let step = &value["step_update"];
                let index = step["step_index"].as_u64()?;
                match step["step_type"].as_str()? {
                    "user_input" if self.last_step.is_none_or(|last| index > last) => {
                        self.last_step = Some(index);
                        self.response = None;
                        Some(Event::Taken {
                            marker: self.pending.pop_front()?,
                        })
                    }
                    "agent_response" => {
                        let (last, text) =
                            self.response.get_or_insert_with(|| (index, String::new()));
                        if index > *last {
                            *last = index;
                            text.clear();
                        }
                        if index == *last {
                            text.push_str(step["text_delta"].as_str().unwrap_or_default());
                        }
                        // Captured: agy 1.5.28, 2026-12-10. A response that only calls a tool ends with no text.
                        let whole = (index == *last && step["state"] == "DONE" && !text.is_empty())
                            .then(|| text.clone())?;
                        Some(self.steps.step(StepKind::Text { text: whole }))
                    }
                    // Captured: agy 1.5.28, 2026-12-10. A tool step is ACTIVE once, with `tool_info.parameters`,
                    // also when it runs for 20 s, then ends once. Tools of one response run one after another.
                    "tool" => {
                        let id = index.to_string();
                        match tool_end(step) {
                            Some((ok, body)) => Some(self.steps.result(&id, ok, body.len() as u64)),
                            None if step["state"] == "ACTIVE" => {
                                let tool =
                                    step["tool_name"].as_str().unwrap_or_default().to_owned();
                                let info = &step["tool_info"];
                                let label = tool_label(&info["parameters"]);
                                // An uncounted call is not kept, so its result names none.
                                Some(if self.uncounted {
                                    self.steps.step(StepKind::ToolCall { tool, label })
                                } else {
                                    self.steps.call(&id, tool, label)
                                })
                            }
                            None => None,
                        }
                    }
                    _ => None,
                }
            }
            "result" => {
                let result = &value["result"];
                let status = result["status"].as_str()?;
                let reason = result["finished_reason"].as_str();
                // Captured: SIGTERM during a tool emitted `interrupted` then exited 1 with
                // stdin still open. Leave the turn for atmd's normal stopped-agent cleanup.
                if reason == Some("interrupted") {
                    return None;
                }
                // A print deadline reports partial text as SUCCESS, with `print_timeout`.
                let error = result["error"]
                    .as_str()
                    .filter(|error| !error.is_empty())
                    .or_else(|| reason.filter(|reason| !reason.is_empty()))
                    .or((status != "SUCCESS").then_some(status));
                Some(Event::Answered {
                    text: self
                        .response
                        .take()
                        .map_or_else(String::new, |(_, text)| text),
                    error: error.map(str::to_owned),
                })
            }
            _ => None,
        }
    }
}

/// Captured: agy 1.5.28, 2026-12-10: `run_command` has `CommandLine` and `read_file` has `Path`. Another tool's
/// parameters were not captured, so it has no label.
fn tool_label(parameters: &Value) -> String {
    match parameters["CommandLine"].as_str() {
        Some(command) => command_label(command),
        None => parameters["Path"].as_str().map(label).unwrap_or_default(),
    }
}

/// Whether a tool step that has ended succeeded, and the text it ended with; `None` while it runs.
// Captured: agy 1.5.28, 2026-12-10. It ends DONE with `tool_info.output`, or ERROR with `tool_info.error.message`
// when the tool itself failed (a file that does not exist).
fn tool_end(step: &Value) -> Option<(bool, &str)> {
    let info = &step["tool_info"];
    match step["state"].as_str()? {
        "DONE" => {
            let output = info["output"].as_str().unwrap_or_default();
            let ok = step["tool_name"] != "run_command" || command_succeeded(output);
            Some((ok, output))
        }
        "ERROR" => {
            let error = &info["error"];
            Some((false, error["message"].as_str().unwrap_or_default()))
        }
        _ => None,
    }
}

/// Captured: agy 1.5.28, 2026-12-10. A `run_command` that ran and failed is still DONE. Its output says
/// "Command exited with code 1." (after a "Duration: 20s" line when it ran long), then "Command output:" and what
/// the command printed.
fn command_succeeded(output: &str) -> bool {
    output
        .lines()
        .take_while(|line| *line != "Command output:")
        .find_map(|line| line.strip_prefix("Command exited with code "))
        .is_none_or(|code| code == "0.")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured: agy 1.5.22, 2026-12-02. Excerpts omit fields and error detail not relevant here.
    const INPUT_0: &str = r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#;
    const INPUT_2: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"user_input"}}"#;
    const INPUT_4: &str = r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"user_input"}}"#;
    const INPUT_6: &str = r#"{"event":"step_update","step_update":{"step_index":6,"state":"DONE","step_type":"user_input"}}"#;
    const TOOL_ACTIVE: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command"}}"#;
    const TOOL_DONE: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#;
    const STREAMING: &str = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"FIRST-FINAL\n"}}"#;
    const FIRST_A: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-A\n"}}"#;
    const FIRST_TOOL: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-TOOL\n"}}"#;
    const SECOND_TOOL: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"SECOND-TOOL\n"}}"#;
    const FIRST_FINAL: &str = r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-FINAL\n\nThe river at dawn was a ribbon of pewter and silver, winding through the alder trees\n"}}"#;
    const SECOND_FINAL: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"SECOND-FINAL\n"}}"#;
    const FIRST_TWO: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-TWO\n"}}"#;
    const SECOND_TWO: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"SECOND-TWO\n"}}"#;
    const THIRD_TWO: &str =
        r#"{"event":"result","result":{"status":"SUCCESS","response":"THIRD-TWO\n"}}"#;

    fn taken(marker: &str) -> Vec<Event> {
        vec![Event::Taken {
            marker: marker.into(),
        }]
    }

    fn answered(text: &str, error: Option<&str>) -> Vec<Event> {
        vec![Event::Answered {
            text: text.into(),
            error: error.map(str::to_owned),
        }]
    }

    /// The line yields steps only: no turn starts or ends on it.
    fn steps_only(agy: &mut Agy, line: &str) {
        let events = agy.read(line);
        assert!(
            events.iter().all(|event| matches!(event, Event::Step(_))),
            "{events:?}"
        );
    }

    fn final_delta(agy: &mut Agy, index: u64, text: &str) {
        let line = json!({"event":"step_update","step_update":{
            "step_index":index,"state":"DONE","step_type":"agent_response","text_delta":text
        }});
        steps_only(agy, &line.to_string());
    }

    fn step(kind: StepKind) -> Event {
        Event::Step(kind)
    }

    fn call(tool: &str, label: &str) -> Event {
        step(StepKind::ToolCall {
            tool: tool.into(),
            label: label.into(),
        })
    }

    fn result(call: u64, ok: bool, size: usize) -> Event {
        step(StepKind::ToolResult {
            call: Some(call),
            ok,
            size: size as u64,
        })
    }

    fn text(text: &str) -> Event {
        step(StepKind::Text { text: text.into() })
    }

    // Captured: agy 1.5.28, 2026-12-10, real headless runs: the whole stdout of one turn each. Only the conversation
    // id is replaced, and the folder in the failed command's first line.
    const TWO_TOOL_TURN: &str = include_str!("../tests/fixtures/two-tool-turn.jsonl");
    const FAILED_COMMAND_TURN: &str = include_str!("../tests/fixtures/failed-command-turn.jsonl");
    const MISSING_FILE_TURN: &str = include_str!("../tests/fixtures/missing-file-turn.jsonl");
    const LONG_COMMAND_TURN: &str = include_str!("../tests/fixtures/long-command-turn.jsonl");

    /// What a whole captured turn yields, between the `Taken` that starts it and the `Answered` that ends it.
    fn turn_steps(lines: &str) -> Vec<Event> {
        let mut agy = Agy::default();
        agy.enqueued("first");
        let mut events: Vec<_> = lines.lines().flat_map(|line| agy.read(line)).collect();
        assert_eq!(events.remove(0), taken("first")[0]);
        let last = events.pop();
        assert!(
            matches!(last, Some(Event::Answered { error: None, .. })),
            "{last:?}"
        );
        events
    }

    #[test]
    fn a_turn_reports_each_tool_call_its_result_and_each_text() {
        assert_eq!(
            turn_steps(TWO_TOOL_TURN),
            [
                call("run_command", "ls"),
                result(
                    1,
                    true,
                    "Command exited with code 0.\n\nCommand output:\nhello.txt\r\n".len()
                ),
                text("I see a single file in the workspace: [hello.txt](file:///tmp/agy-demo/hello.txt).\n"),
                call("read_file", "/tmp/agy-demo/hello.txt"),
                result(4, true, "2 lines, 28 bytes".len()),
                text("[hello.txt](file:///tmp/agy-demo/hello.txt) says:\n\n```\nhello from demo\nsecond line\n```\n"),
            ]
        );
    }

    #[test]
    fn a_command_that_exits_with_an_error_is_a_failed_result() {
        let output =
            "Command exited with code 1.\n\nCommand output:\ncat: /no/such/file: No such file or directory\r\n";
        assert_eq!(
            turn_steps(FAILED_COMMAND_TURN),
            [
                call("run_command", "cat /no/such/file"),
                result(1, false, output.len()),
                text("The command `cat /no/such/file` failed with exit code 1 because `/no/such/file` does not exist.\n"),
            ]
        );
        // After a duration line too.
        assert!(!command_succeeded(
            "Duration: 20s\nCommand exited with code 1.\n\nCommand output:\n"
        ));
    }

    #[test]
    fn text_that_reads_like_an_exit_code_fails_no_result() {
        // What a command printed is not agy's word on how it ended.
        assert!(command_succeeded(
            "Command exited with code 0.\n\nCommand output:\nCommand exited with code 1.\n"
        ));
        assert!(command_succeeded(
            "Command output:\nCommand exited with code 1.\n"
        ));
        // Nor is the output of a tool that is not a command.
        let mut agy = Agy::default();
        let tool = |state: &str, info: Value| {
            json!({"event":"step_update","step_update":{
                "step_index":2,"state":state,"step_type":"tool","tool_name":"read_file","tool_info":info
            }})
            .to_string()
        };
        let output = "Command exited with code 1.";
        agy.read(&tool(
            "ACTIVE",
            json!({"parameters":{"Path":"/tmp/agy-demo/log.txt"}}),
        ));
        assert_eq!(
            agy.read(&tool("DONE", json!({"output":output}))),
            [result(1, true, output.len())]
        );
    }

    #[test]
    fn a_tool_that_ends_in_error_is_a_failed_result() {
        assert_eq!(
            turn_steps(MISSING_FILE_TURN),
            [
                call("read_file", "/tmp/agy-demo/none.txt"),
                result(1, false, "file does not exist".len()),
                text("The file `/tmp/agy-demo/none.txt` does not exist.\n"),
            ]
        );
    }

    #[test]
    fn a_long_command_is_one_call_and_one_result() {
        let output = "Duration: 20s\nCommand exited with code 0.\n\nCommand output:\ntick\r\ntick\r\ntick\r\ntick\r\n";
        assert_eq!(
            turn_steps(LONG_COMMAND_TURN),
            [
                call("run_command", "for i in 1 2 3 4; do echo tick; sleep 5; done"),
                result(1, true, output.len()),
                text("The command is currently running in the background (it has printed two `tick` lines so far). I'll share the complete output as soon as it finishes.\n"),
                text("The command finished with exit code `0` (in 20s) and produced the following output:\n\n```\ntick\ntick\ntick\ntick\n```\n"),
            ]
        );
    }

    #[test]
    fn a_tool_step_with_no_name_is_still_a_call_and_its_result() {
        let mut agy = Agy::default();
        let tool = |state: &str| {
            json!({"event":"step_update","step_update":{"step_index":2,"state":state,"step_type":"tool"}})
                .to_string()
        };
        assert_eq!(agy.read(&tool("ACTIVE")), [call("", "")]);
        assert_eq!(agy.read(&tool("DONE")), [result(1, true, 0)]);
    }

    #[test]
    fn a_result_line_holds_its_body() {
        let agy = Agy::default();
        let bodies = |lines: &str| -> Vec<_> {
            lines.lines().filter_map(|line| agy.body(line, 0)).collect()
        };
        assert_eq!(
            bodies(TWO_TOOL_TURN),
            [
                "Command exited with code 0.\n\nCommand output:\nhello.txt\r\n",
                "2 lines, 28 bytes"
            ]
        );
        assert_eq!(bodies(MISSING_FILE_TURN), ["file does not exist"]);
        // One result a line.
        assert!(TWO_TOOL_TURN
            .lines()
            .all(|line| agy.body(line, 1).is_none()));
    }

    #[test]
    fn a_restart_during_a_tool_keeps_its_call_number() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        let mut lines = TWO_TOOL_TURN.lines();
        // The init line, the input, a response with no text, and the first tool starting.
        for line in lines.by_ref().take(4) {
            agy.read(line);
        }
        let mut restored = Agy::default();
        restored.restore(&agy.save());
        let output = "Command exited with code 0.\n\nCommand output:\nhello.txt\r\n";
        assert_eq!(
            restored.read(lines.next().unwrap()),
            [result(1, true, output.len())]
        );
    }

    #[test]
    fn a_state_saved_before_steps_still_restores() {
        let mut agy = Agy::default();
        agy.restore(&json!([["second"], 0, [1, "FIRST"]]));
        final_delta(&mut agy, 1, "-A\n");
        assert_eq!(agy.read(FIRST_A), answered("FIRST-A\n", None));
        assert!(agy.read(INPUT_0).is_empty());
        assert_eq!(agy.read(INPUT_2), taken("second"));
    }

    #[test]
    fn results_name_no_call_once_a_state_saved_before_steps_is_restored() {
        // The run's steps before that state were never counted, so a call's number would be wrong.
        let mut agy = Agy::default();
        agy.restore(&json!([["first"], null, null]));
        let mut restored = Agy::default();
        let mut calls = Vec::new();
        for (n, line) in TWO_TOOL_TURN.lines().enumerate() {
            // Between the first tool's start and its end.
            if n == 4 {
                restored.restore(&agy.save());
            }
            let events = if n < 4 {
                agy.read(line)
            } else {
                restored.read(line)
            };
            if let [Event::Step(StepKind::ToolResult { call, .. })] = events[..] {
                calls.push(call);
            }
        }
        assert_eq!(calls, [None, None]);
        assert_eq!(restored.save()[3]["calls"], json!([]));
    }

    #[test]
    fn prompt_then_answer() {
        let mut agy = Agy::default();
        let text = "hello\n\"there\"";
        let wire = agy.line("first", text, false);
        agy.enqueued("first");
        assert_eq!(wire.lines().count(), 1);
        assert!(wire.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&wire).unwrap(),
            json!({"event":"user","message":{"content":text}})
        );
        assert!(matches!(agy.ack_mode(), AckMode::Queue(_)));
        assert_eq!(agy.read(INPUT_0), taken("first"));
        final_delta(&mut agy, 1, "FIRST-A\n");
        assert_eq!(agy.read(FIRST_A), answered("FIRST-A\n", None));
    }

    #[test]
    fn dropping_an_unsent_firing_preserves_the_markers_around_it() {
        let mut agy = Agy::default();
        let AckMode::Queue(queue) = agy.ack_mode() else {
            panic!("agy tracks input order");
        };
        queue.enqueued("first");
        queue.enqueued("paused-firing");
        queue.enqueued("third");
        queue.dropped("paused-firing");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        assert_eq!(agy.read(INPUT_2), taken("third"));
        assert!(agy.read(INPUT_4).is_empty());
    }

    #[test]
    fn line_written_during_tool_execution_starts_its_own_turn() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        steps_only(&mut agy, TOOL_ACTIVE);
        agy.enqueued("second");
        steps_only(&mut agy, TOOL_DONE);
        final_delta(&mut agy, 3, "FIRST-TOOL\n");
        assert_eq!(agy.read(FIRST_TOOL), answered("FIRST-TOOL\n", None));
        assert_eq!(agy.read(INPUT_4), taken("second"));
        final_delta(&mut agy, 5, "SECOND-TOOL\n");
        assert_eq!(agy.read(SECOND_TOOL), answered("SECOND-TOOL\n", None));
    }

    #[test]
    fn line_written_during_final_text_starts_its_own_turn() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        assert!(agy.read(STREAMING).is_empty());
        agy.enqueued("second");
        final_delta(&mut agy, 1, "\nThe river at dawn was a ribbon of pewter and silver, winding through the alder trees\n");
        assert_eq!(
            agy.read(FIRST_FINAL),
            answered("FIRST-FINAL\n\nThe river at dawn was a ribbon of pewter and silver, winding through the alder trees\n", None)
        );
        assert_eq!(agy.read(INPUT_2), taken("second"));
        final_delta(&mut agy, 3, "SECOND-FINAL\n");
        assert_eq!(agy.read(SECOND_FINAL), answered("SECOND-FINAL\n", None));
    }

    #[test]
    fn two_mid_turn_lines_each_start_a_turn_in_order() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        steps_only(&mut agy, TOOL_ACTIVE);
        agy.enqueued("second");
        agy.enqueued("third");
        steps_only(&mut agy, TOOL_DONE);
        final_delta(&mut agy, 3, "FIRST-TWO\n");
        assert_eq!(agy.read(FIRST_TWO), answered("FIRST-TWO\n", None));
        assert_eq!(agy.read(INPUT_4), taken("second"));
        final_delta(&mut agy, 5, "SECOND-TWO\n");
        assert_eq!(agy.read(SECOND_TWO), answered("SECOND-TWO\n", None));
        assert_eq!(agy.read(INPUT_6), taken("third"));
        final_delta(&mut agy, 7, "THIRD-TWO\n");
        assert_eq!(agy.read(THIRD_TWO), answered("THIRD-TWO\n", None));
    }

    #[test]
    fn verdict_uses_the_last_assistant_step_not_the_joined_result() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        let progress = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"Running `sleep 15`, waiting for it to finish.\n"}}"#;
        let first = r#"{"event":"step_update","step_update":{"step_index":5,"state":"ACTIVE","step_type":"agent_response","text_delta":"first"}}"#;
        let last = r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"\n"}}"#;
        let result = r#"{"event":"result","result":{"status":"SUCCESS","response":"Running `sleep 15`, waiting for it to finish.\nfirst\n"}}"#;
        assert_eq!(
            agy.read(progress),
            [text("Running `sleep 15`, waiting for it to finish.\n")]
        );
        assert!(agy.read(first).is_empty());
        let mut restored = Agy::default();
        restored.restore(&agy.save());
        assert_eq!(restored.read(last), [text("first\n")]);
        assert_eq!(restored.read(result), answered("first\n", None));
    }

    #[test]
    fn terminal_interruption_leaves_the_turn_for_stop_cleanup() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        steps_only(&mut agy, TOOL_ACTIVE);
        assert!(agy.read("error: interrupted").is_empty());
        let interrupted = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"interrupted","num_turns":1,"finished_reason":"interrupted"}}"#;
        assert!(agy.read(interrupted).is_empty());
    }

    #[test]
    fn errors_and_timeouts_are_not_successful_answers() {
        let mut agy = Agy::default();
        let unknown_model = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"invalid model selection (--model \"atm-m19-no-such-model\" --effort \"\"): model atm-m19-no-such-model is not recognized as a known model or custom model in settings","num_turns":0,"finished_reason":"error"}}"#;
        assert_eq!(
            agy.read(unknown_model),
            answered("", Some("invalid model selection (--model \"atm-m19-no-such-model\" --effort \"\"): model atm-m19-no-such-model is not recognized as a known model or custom model in settings"))
        );
        let malformed = r#"{"event":"result","result":{"status":"ERROR","response":"VALID\n","error":"failed to decode stream input: invalid character 'b' looking for beginning of object key string","finished_reason":"error"}}"#;
        assert_eq!(
            agy.read(malformed),
            answered("", Some("failed to decode stream input: invalid character 'b' looking for beginning of object key string"))
        );
        assert!(agy.read("not JSON (stderr)").is_empty());
        agy.enqueued("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        let deadline = r#"{"event":"result","result":{"status":"SUCCESS","response":"","num_turns":1,"finished_reason":"print_timeout"}}"#;
        assert_eq!(agy.read(deadline), answered("", Some("print_timeout")));
    }

    #[test]
    fn restore_keeps_waiting_markers_and_ignores_repeated_or_older_steps() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        // If a later version reports ACTIVE as well as DONE, only the first update counts.
        let active = r#"{"event":"step_update","step_update":{"step_index":0,"state":"ACTIVE","step_type":"user_input"}}"#;
        assert_eq!(agy.read(active), taken("first"));
        agy.enqueued("second");
        agy.enqueued("third");
        let mut restored = Agy::default();
        restored.restore(&agy.save());
        assert!(restored.read(INPUT_0).is_empty());
        assert_eq!(restored.read(INPUT_4), taken("second"));
        assert!(restored.read(INPUT_2).is_empty());
        assert_eq!(restored.read(INPUT_6), taken("third"));
    }

    #[test]
    fn argv_agy() {
        // No `-p`: agy's `-p` takes the prompt as its value and would swallow the next flag.
        let base = [
            "agy",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
        ];
        assert_eq!(argv(None, None, &[]), base);
        let full = argv(
            Some("gemini-4-hydrogen-low"),
            Some("high"),
            &["--x".to_string()],
        );
        assert_eq!(full[..base.len()], base);
        assert_eq!(
            full[base.len()..],
            [
                "--model",
                "gemini-4-hydrogen-low",
                "--effort",
                "high",
                "--x"
            ]
        );
    }

    #[test]
    fn seat_args_adds_skills_workspace_only_when_present() {
        assert!(seat_args(None).is_empty());
        assert_eq!(
            seat_args(Some(Path::new("/state/agents/r1/seat-runtime/agy"))),
            ["--add-dir", "/state/agents/r1/seat-runtime/agy"]
        );
    }

    #[test]
    fn dropped_removes_latest_matching_marker() {
        let mut agy = Agy::default();
        agy.enqueued("first");
        agy.enqueued("second");
        agy.enqueued("first");
        agy.dropped("first");
        assert_eq!(agy.read(INPUT_0), taken("first"));
        assert_eq!(agy.read(INPUT_4), taken("second"));
    }
}
