//! pi: the long-lived headless command line.

use std::collections::VecDeque;
use std::path::PathBuf;

use atm_core::harness::{
    self, AckMode, Dialect, Event, HarnessChoice, HarnessChoiceKind, InterruptDialect, QueueTrack,
    Steps, ToolBodyDialect, TurnStatsDialect, TurnUsage,
};
use atm_core::step::StepKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The long-lived headless command line: program first, `extra` last.
pub fn argv(model: Option<&str>, effort: Option<&str>, extra: &[String]) -> Vec<String> {
    // Captured: pi 1.6.1, 2026-12-02. Stays up before any input; with no --model pi uses
    // its own default.
    let base = ["pi", "--mode", "rpc"];
    let model_args = model.map(|m| ["--model".into(), m.into()]);
    // Captured: pi 1.8.0, 2026-12-05. With a reasoning model and `--thinking high`, RPC `get_state`
    // reported `thinkingLevel: high`.
    let effort_args = effort.map(|e| ["--thinking".into(), e.into()]);
    base.iter()
        .map(|s| s.to_string())
        .chain(model_args.into_iter().flatten())
        .chain(effort_args.into_iter().flatten())
        .chain(extra.iter().cloned())
        .collect()
}

/// Extend the stock system prompt with the seat's soul (Pi 1.8.0 `--help`).
pub fn soul_args(soul: &str) -> [String; 2] {
    // Pi also treats the argument as a file path if it exists. Frame the text so a soul
    // like `README.md` doesn't resolve to an ordinary file in the seat's working directory.
    [
        "--append-system-prompt".into(),
        format!("# Seat soul\n\n{soul}"),
    ]
}

// Captured: pi 1.8.0 (`pi --help`), 2026-12-12.
// `--thinking <level>`: Set thinking level: off, minimal, low, medium, high, xhigh, max.
const EFFORTS: [(&str, &str); 7] = [
    ("off", "No thinking"),
    ("minimal", "Minimal thinking"),
    ("low", "Low thinking"),
    ("medium", "Medium thinking"),
    ("high", "High thinking"),
    ("xhigh", "Extra-high thinking"),
    ("max", "Maximum thinking"),
];

/// Fixed thinking/effort choices accepted by `pi --thinking`.
pub fn choices() -> Vec<HarnessChoice> {
    EFFORTS
        .into_iter()
        .map(|(name, description)| HarnessChoice {
            kind: HarnessChoiceKind::Effort,
            name: name.to_owned(),
            description: description.to_owned(),
        })
        .collect()
}

/// CLI flags for a seat's isolated skills and optional built-in MCP extension.
pub fn seat_args(skill_dirs: &[PathBuf], has_mcps: bool) -> Vec<String> {
    // Captured: pi 1.6.1, 2026-12-03. `--no-skills` alone leaves extension-contributed skills;
    // `--no-extensions --no-skills --no-prompt-templates --no-context-files` removes personal
    // extensions, skills, templates and `agent/AGENTS.md`. `--no-extensions` also disables
    // built-in MCP, so `-e builtin:mcp` re-enables `~/.pi/agent/mcp.json` when the seat has
    // MCPs; `--skill <dir>` loads each seat skill alongside `--no-skills`.
    let mut args = vec![
        "--no-extensions".to_owned(),
        "--no-skills".to_owned(),
        "--no-prompt-templates".to_owned(),
        "--no-context-files".to_owned(),
    ];
    if has_mcps {
        args.push("-e".to_owned());
        args.push("builtin:mcp".to_owned());
    }
    for dir in skill_dirs {
        args.push("--skill".to_owned());
        args.push(dir.to_string_lossy().into_owned());
    }
    args
}

/// What pi's RPC lines mean to atmd. Saved whole.
#[derive(Default, Serialize, Deserialize)]
pub struct Pi {
    accepted: VecDeque<String>,
    held_error: Option<(String, String)>,
    steps: Steps,
    /// Between `agent_start` and `agent_settled`. Saved: a restart that resumes past `agent_start` still waits for
    /// pi to settle before asking its question.
    running: bool,
    /// Prompts written whose response has not come: if pi takes one with no response at all, its echo is the
    /// oldest of these.
    #[serde(default)]
    sent: VecDeque<String>,
    /// Prompts taken before their response came: a late one is not accepted again.
    #[serde(default)]
    early: Vec<String>,
    /// A prompt has been taken since pi last answered: a turn is open.
    #[serde(default)]
    open: bool,
    /// The completed model messages of the open ATM turn, including calls followed by a tool or retry.
    #[serde(default)]
    usage: TurnUsage,
}

type Saved = (VecDeque<String>, Option<(String, String)>);

// Captured: pi 1.6.1, 2026-12-04. The argument that names what each built-in tool works on, most telling first:
// bash `command`; grep and find `pattern` (then `path`); read, edit, write and ls `path` (pi's tool schemas).
const MAIN: [&str; 3] = ["command", "pattern", "path"];

/// A tool result's body: its text parts joined.
fn body(result: &Value) -> String {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Dialect for Pi {
    fn line(&self, marker: &str, text: &str, _busy: bool) -> String {
        // Captured: pi 1.6.1, 2026-12-02. This starts a turn when idle and steers when busy.
        format!(
            "{}\n",
            json!({"id": marker, "type": "prompt", "message": text, "streamingBehavior": "steer"})
        )
    }

    fn ack_mode(&mut self) -> AckMode<'_> {
        AckMode::Queue(self)
    }

    fn interrupter(&self) -> Option<&dyn InterruptDialect> {
        Some(self)
    }

    fn tool_bodies(&self) -> Option<&dyn ToolBodyDialect> {
        Some(self)
    }

    fn turn_stats(&self) -> Option<&dyn TurnStatsDialect> {
        Some(self)
    }

    fn read(&mut self, line: &str) -> Vec<Event> {
        let events = self.read_line(line);
        self.turns(events)
    }

    fn save(&self) -> Value {
        json!(self)
    }

    fn restore(&mut self, saved: &Value) {
        let saved = harness::snapshot(saved);
        // Older states are arrays, which would also read as a `Pi` (field by field), so they are tried first.
        if let Ok((accepted, held_error, steps, running)) = Deserialize::deserialize(saved.as_ref())
        {
            // Saved as a tuple, before `sent`, `early` and `open`: a run going on is taken to have its turn open.
            (
                self.accepted,
                self.held_error,
                self.steps,
                self.running,
                self.open,
            ) = (accepted, held_error, steps, running, running);
        } else if let Ok((accepted, held_error, steps)) = Deserialize::deserialize(saved.as_ref()) {
            // Saved before `running`.
            (self.accepted, self.held_error, self.steps) = (accepted, held_error, steps);
        } else if let Ok(state) = Saved::deserialize(saved.as_ref()) {
            // Saved before steps.
            (self.accepted, self.held_error) = state;
        } else if let Ok(pi) = Pi::deserialize(saved.as_ref()) {
            *self = pi;
        }
    }
}

impl QueueTrack for Pi {
    fn enqueued(&mut self, marker: &str) {
        self.sent.push_back(marker.to_owned());
    }

    fn dropped(&mut self, marker: &str) {
        if let Some(index) = self.sent.iter().rposition(|sent| sent == marker) {
            self.sent.remove(index);
        }
    }
}

impl InterruptDialect for Pi {
    fn interrupt(&self, marker: &str) -> String {
        // Captured: pi 1.6.1, 2026-12-04. Mid-tool it kills the tool (`tool_execution_end` `isError`), then
        // `turn_end` `stopReason` `aborted` and `agent_end` `willRetry:false`, so the turn is answered with the
        // error `aborted`; the `response` for `abort` comes after. pi stays up and the next prompt has the context.
        // When idle, pi answers `success` and does nothing.
        // Captured: pi 1.6.1, docs/rpc-commands.md: "`abort` continues queued messages when they remain in the
        // session"; `clear_queue` first removes them, answering with their text (`data.steering`, `data.followUp`).
        format!(
            "{}\n{}\n",
            json!({"id": format!("{marker}-clear"), "type": "clear_queue"}),
            json!({"id": marker, "type": "abort"})
        )
    }
}

impl ToolBodyDialect for Pi {
    fn body(&self, line: &str, nth: usize) -> Option<String> {
        let value: Value = serde_json::from_str(line).ok()?;
        (value.get("type").and_then(Value::as_str) == Some("tool_execution_end") && nth == 0)
            .then(|| value.get("result").map(body).unwrap_or_default())
    }
}

impl TurnStatsDialect for Pi {
    fn settled(&self) -> bool {
        // Captured: pi 1.6.1, 2026-12-04, real runs on gpt-5.6-luna: a run is `agent_start`, its turns, then
        // `turn_end` (`stopReason` `stop`, or `aborted` after an abort), `agent_end` (`willRetry:false`) and
        // `agent_settled` (`aborted`), each its own line, the last two possibly after atmd has read the first.
        !self.running
    }

    fn after_turn(&self) -> String {
        // Captured: pi 1.6.1, 2026-12-04. pi's output never gives the context window: an assistant message's
        // `usage` has `totalTokens` and no window. Asked, pi answers `{"type":"response","command":
        // "get_session_stats","success":true,"data":{..., "contextUsage":{"tokens","contextWindow","percent"}}}`;
        // `contextUsage` is left out with no model or window, and `tokens` is null just after a compaction
        // (pi's docs/rpc-commands.md). atmd asks once each turn ends (owner, via the chief: "pi should have
        // those stats").
        format!("{}\n", json!({"type": "get_session_stats"}))
    }
}

impl Pi {
    /// Keeps whether a turn is open. pi begins no turn of its own: a step or an answer with no prompt taken since it
    /// last answered is evidence that it took the oldest it accepted, and its echo was lost. Given before the step,
    /// which would otherwise begin a turn nobody started.
    fn turns(&mut self, events: Vec<Event>) -> Vec<Event> {
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            match &event {
                Event::Taken { .. } => self.open = true,
                Event::Step(_) | Event::Answered { .. } => {
                    if !self.open {
                        if let Some(marker) = self.accepted.pop_front() {
                            out.push(Event::Taken { marker });
                        }
                    }
                    self.open = matches!(event, Event::Step(_));
                    if !self.open {
                        let usage = std::mem::take(&mut self.usage);
                        if usage != TurnUsage::default() {
                            out.push(Event::TurnUsage(usage));
                        }
                    }
                }
                _ => {}
            }
            out.push(event);
        }
        out
    }

    /// One line's events, before [`Pi::turns`].
    fn read_line(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let kind = value.get("type").and_then(Value::as_str);
        let clearing = kind == Some("response")
            && value.get("command").and_then(Value::as_str) == Some("clear_queue");
        if clearing && value.get("success").and_then(Value::as_bool) == Some(false) {
            // Not cleared (the shape of any refused command, as for `abort`): everything accepted and not yet
            // taken is still queued, and runs next.
            return self
                .accepted
                .iter()
                .map(|marker| Event::Kept {
                    marker: marker.clone(),
                })
                .collect();
        }
        if clearing {
            // What was queued and not yet taken, oldest first: the prompts accepted and not yet echoed.
            let cleared = ["steering", "followUp"]
                .into_iter()
                .filter_map(|queue| value.get("data")?.get(queue)?.as_array())
                .map(Vec::len)
                .sum::<usize>();
            let cleared = cleared.min(self.accepted.len());
            return self
                .accepted
                .drain(..cleared)
                .map(|marker| Event::Withdrawn { marker })
                .collect();
        }
        if kind == Some("agent_settled") {
            // The run is over, and with it pi's queue: what it accepted and never took, it dropped (at an abort
            // whose clear_queue answer was lost, say). Those wait again, and no later echo is matched to them.
            // Captured: pi 1.6.1, 2026-12-04: a queued prompt is taken (its echo) before the run's agent_end
            // and agent_settled.
            // A turn still open ends here too: its end (agent_end, say) was lost. With an error held from its
            // turn_end, that is how it ended; else aborted, if pi says the run was.
            let mut events = Vec::new();
            let held = self.held_error.take();
            if self.open || held.is_some() {
                let (text, error) = match held {
                    Some((text, reason)) => (text, Some(reason)),
                    None => (
                        String::new(),
                        (value.get("aborted").and_then(Value::as_bool) == Some(true))
                            .then(|| harness::ABORTED.to_owned()),
                    ),
                };
                events.push(Event::Answered { text, error });
            }
            events.extend(
                self.accepted
                    .drain(..)
                    .map(|marker| Event::Withdrawn { marker }),
            );
            events.extend(self.event(&value));
            return events;
        }
        if kind == Some("message_end")
            && value
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("user")
        {
            // An abort that leaves a queue (clear_queue refused) ends the turn it ran, and pi goes on to what is
            // queued in the same run (docs/rpc-commands.md, above): no agent_end for the aborted turn, so its end
            // is here, ahead of the message that begins the next.
            if let Some((text, reason)) = self.held_error.take_if(|(_, reason)| reason == "aborted")
            {
                let ended = Event::Answered {
                    text,
                    error: Some(reason),
                };
                return std::iter::once(ended).chain(self.event(&value)).collect();
            }
        }
        self.event(&value).into_iter().collect()
    }

    /// pi 1.8.0: the final assistant message appears on both `message_end` and `turn_end`. Only take it from
    /// `message_end`. Each message reports its own tokens and dollar estimate, not session totals.
    fn count_message(&mut self, message: &Value) {
        let first = self.usage.calls.is_none();
        self.usage.calls = Some(self.usage.calls.unwrap_or(0).saturating_add(1));
        let reported = &message["usage"];
        for (sum, key) in [
            (&mut self.usage.input, "input"),
            (&mut self.usage.cache_read, "cacheRead"),
            (&mut self.usage.cache_write, "cacheWrite"),
            (&mut self.usage.output, "output"),
        ] {
            let previous = if first { Some(0) } else { *sum };
            *sum = previous
                .zip(reported[key].as_u64())
                .and_then(|(a, b)| a.checked_add(b));
        }
        let previous = if first { Some(0.0) } else { self.usage.cost };
        let cost = reported
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .filter(|n| *n >= 0.0);
        self.usage.cost = previous
            .zip(cost)
            .map(|(a, b)| a + b)
            .filter(|n| n.is_finite());
        self.usage.context = reported["totalTokens"].as_u64();
        self.usage.model = message["model"].as_str().map(str::to_owned);
    }

    // Captured: pi 1.6.1, 2026-12-02. Accepted ids match user echoes in order;
    // an error is final only when agent_end says it won't retry.
    // Captured: pi 1.6.1, 2026-12-04. Only a `prompt`'s response is a receipt: `abort` gets one too. Thinking and
    // text arrive whole in `message_update` `thinking_end` and `text_end` (`content`); a tool runs between
    // `tool_execution_start` (`toolCallId`, `toolName`, `args`) and `tool_execution_end` (`result`, `isError`).
    fn event(&mut self, value: &Value) -> Option<Event> {
        let message = &value["message"];
        match value["type"].as_str()? {
            "message_update" => {
                let part = &value["assistantMessageEvent"];
                let text = part["content"]
                    .as_str()
                    .filter(|t| !t.is_empty())?
                    .to_owned();
                let kind = match part["type"].as_str()? {
                    // Captured: pi 1.6.1, 2026-12-04 (gpt-5.6-luna): reasoning comes as markdown headings,
                    // "**Planning exact bash command execution**"; the marks are left out.
                    "thinking_end" => StepKind::Thinking {
                        text: text.replace("**", ""),
                    },
                    "text_end" => StepKind::Text { text },
                    _ => return None,
                };
                Some(self.steps.step(kind))
            }
            "tool_execution_start" => {
                let id = value["toolCallId"].as_str()?;
                let tool = value["toolName"].as_str()?.to_owned();
                Some(
                    self.steps
                        .call(id, tool, harness::tool_label(&value["args"], &MAIN)),
                )
            }
            "tool_execution_end" => {
                let id = value["toolCallId"].as_str()?;
                let ok = value["isError"].as_bool() != Some(true);
                let size = body(&value["result"]).len() as u64;
                Some(self.steps.result(id, ok, size))
            }
            // Not a receipt: only a prompt's response is.
            "response" if value["command"] == "get_session_stats" => {
                let usage = value.get("data")?.get("contextUsage")?;
                Some(Event::Context {
                    used: usage.get("tokens")?.as_u64()?,
                    window: usage.get("contextWindow")?.as_u64()?,
                })
            }
            // Captured: pi 1.6.1, 2026-12-04: {"id":M,"type":"response","command":"abort","success":true}, after
            // the turn it ended has settled. A refusal is `success:false` with `error`, as for a prompt.
            "response" if value["command"] == "abort" => Some(Event::Interrupt {
                marker: value["id"].as_str()?.to_owned(),
                error: (value["success"] != true).then(|| {
                    value["error"]
                        .as_str()
                        .unwrap_or("pi refused the abort")
                        .to_owned()
                }),
            }),
            "response" if value["command"] == "prompt" => {
                let marker = value["id"].as_str()?.to_owned();
                self.sent.retain(|sent| *sent != marker);
                if let Some(at) = self.early.iter().position(|early| *early == marker) {
                    // Late: pi took it before this came.
                    self.early.remove(at);
                    return None;
                }
                if value["success"].as_bool()? {
                    self.accepted.push_back(marker.clone());
                    Some(Event::Received { marker })
                } else {
                    let why = value["error"]
                        .as_str()
                        .unwrap_or("pi refused the prompt")
                        .to_owned();
                    Some(Event::Refused { marker, why })
                }
            }
            "message_end" if message["role"] == "user" => {
                let marker = match self.accepted.pop_front() {
                    Some(marker) => marker,
                    // pi took a prompt it has not answered with a response (lost, or yet to come): it takes them
                    // in the order written, so the oldest. Remove any replayed duplicate of the same marker.
                    None => {
                        let marker = self.sent.pop_front()?;
                        self.sent.retain(|sent| *sent != marker);
                        self.early.push(marker.clone());
                        marker
                    }
                };
                Some(Event::Taken { marker })
            }
            "message_end" if message["role"] == "assistant" => {
                self.count_message(message);
                None
            }
            "turn_end" if message["role"] == "assistant" => {
                let reason = message["stopReason"].as_str()?;
                if reason == "toolUse" {
                    return None;
                }
                let text = message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if reason == "stop" {
                    Some(Event::Answered { text, error: None })
                } else {
                    self.held_error = Some((text, reason.to_owned()));
                    None
                }
            }
            "agent_start" => {
                self.running = true;
                None
            }
            "agent_settled" => {
                self.running = false;
                None
            }
            "agent_end" => {
                // Present in every captured agent_end; one without it is taken as final, or the turn never ends.
                let will_retry = value["willRetry"].as_bool().unwrap_or(false);
                let (text, reason) = self.held_error.take()?;
                if will_retry {
                    None
                } else {
                    Some(Event::Answered {
                        text,
                        error: Some(reason),
                    })
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured: pi 1.6.1, 2026-12-02. RPC fixtures omit fields not read by the dialect.
    const STARTED: &str = r#"{"id":"p1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}"#;
    const QUEUED_ONE: &str = r#"{"id":"s1","type":"response","command":"prompt","success":true,"data":{"disposition":"queued"}}"#;
    const QUEUED_TWO: &str = r#"{"id":"s2","type":"response","command":"prompt","success":true,"data":{"disposition":"queued"}}"#;
    const ECHO_PROMPT: &str = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"Use the bash tool now to run exactly sleep 4, then answer FIRST. Do not skip the tool."}]}}"#;
    const ECHO_ONE: &str = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"Steer one: answer ONE."}]}}"#;
    const ECHO_TWO: &str = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"Steer two: answer TWO."}]}}"#;
    const GAP: &str = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","name":"bash","arguments":{"command":"sleep 4","timeout":10}}]}}"#;
    const ONE: &str = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","thinking":""},{"type":"text","text":"ONE"}]}}"#;
    const TWO: &str = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","thinking":""},{"type":"text","text":"TWO"}]}}"#;
    const ERROR: &str = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"error","content":[],"errorMessage":"503: {\"message\":\"Service unavailable\",\"type\":\"server_error\"}"}}"#;
    const RETRY: &str = r#"{"type":"agent_end","willRetry":true}"#;
    const END: &str = r#"{"type":"agent_end","willRetry":false}"#;

    fn pi() -> Pi {
        Pi::default()
    }

    fn received(marker: &str) -> Vec<Event> {
        vec![Event::Received {
            marker: marker.into(),
        }]
    }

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

    #[test]
    fn one_usage_report_per_atm_turn_without_session_stats() {
        // pi 1.8.0, 2026-12-07: one tool turn followed by a plain one, no context or stats query.
        let mut pi = pi();
        let frames = include_str!("../tests/fixtures/turn-usage.jsonl");
        let mut reports = Vec::new();
        for line in frames.lines() {
            let events = pi.read(line);
            for (index, event) in events.iter().enumerate() {
                if let Event::TurnUsage(usage) = event {
                    assert!(matches!(
                        events.get(index + 1),
                        Some(Event::Answered { .. })
                    ));
                    reports.push(usage.clone());
                }
            }
            let mut restored = Pi::default();
            restored.restore(&pi.save());
            pi = restored;
        }
        assert_eq!(reports.len(), 2);
        for (report, calls, input, output, context, cost) in [
            (&reports[0], 2, 2_507, 29, 1_277, 0.005304),
            (&reports[1], 1, 1_291, 6, 1_297, 0.002642),
        ] {
            assert_eq!(report.calls, Some(calls));
            assert_eq!(report.sub_tokens, None);
            assert_eq!(report.input, Some(input));
            assert_eq!(report.cache_read, Some(0));
            assert_eq!(report.cache_write, Some(0));
            assert_eq!(report.output, Some(output));
            assert_eq!(report.context, Some(context));
            assert!((report.cost.unwrap() - cost).abs() < 1e-12);
        }
    }

    #[test]
    fn a_retry_keeps_the_turn_open_and_does_not_report_partial_totals() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert!(pi
            .read(r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":12}}}"#)
            .is_empty());
        assert!(pi.read(ERROR).is_empty());
        assert!(pi.read(RETRY).is_empty());
        assert!(pi.read(r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":20,"output":2,"cost":{"total":0.1},"totalTokens":22}}}"#).is_empty());
        assert_eq!(
            pi.read(ONE),
            [
                Event::TurnUsage(TurnUsage {
                    calls: Some(2),
                    input: Some(32),
                    context: Some(22),
                    ..TurnUsage::default()
                }),
                Event::Answered {
                    text: "ONE".into(),
                    error: None
                }
            ]
        );
    }

    #[test]
    fn prompt_then_answer() {
        let mut pi = pi();
        let message = "hello\n\"there\"";
        for busy in [false, true] {
            let line = pi.line("p1", message, busy);
            assert_eq!(line.lines().count(), 1);
            assert!(line.ends_with('\n'));
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"id":"p1","type":"prompt","message":message,"streamingBehavior":"steer"})
            );
        }
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(ONE), answered("ONE", None));
        assert!(pi.read(END).is_empty());
    }

    #[test]
    fn steer_is_taken_at_the_gap() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        assert!(pi.read(GAP).is_empty());
        assert_eq!(pi.read(ECHO_ONE), taken("s1"));
        assert_eq!(pi.read(ONE), answered("ONE", None));
    }

    #[test]
    fn steer_after_the_answer_gets_its_own() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_TWO), received("s2"));
        assert_eq!(pi.read(ONE), answered("ONE", None));
        assert_eq!(pi.read(ECHO_TWO), taken("s2"));
        assert_eq!(pi.read(TWO), answered("TWO", None));
    }

    #[test]
    fn a_refused_line() {
        let mut pi = pi();
        let refused = r#"{"id":"p2","type":"response","command":"prompt","success":false,"error":"Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."}"#;
        assert_eq!(
            pi.read(refused),
            vec![Event::Refused {
                marker: "p2".into(),
                why: "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.".into(),
            }]
        );
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        assert_eq!(pi.read(ECHO_ONE), taken("s1"));
    }

    #[test]
    fn a_retried_error_is_not_an_answer() {
        let mut pi = pi();
        assert!(pi.read(ERROR).is_empty());
        assert!(pi.read(RETRY).is_empty());
        assert_eq!(pi.read(ONE), answered("ONE", None));
        assert!(pi.read(END).is_empty());
    }

    #[test]
    fn plan_limit_in_free_text_does_not_classify_a_pi_login() {
        // Pi's generic assistant error text has no reliable scope (model, subscription, or transient throttle).
        let line = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"error","errorMessage":"429: usage_limit_reached"}}"#;
        let mut pi = pi();
        assert!(pi.read(line).is_empty());
        assert!(pi.read(RETRY).is_empty());
        assert!(pi.read(line).is_empty());
        assert_eq!(pi.read(END), answered("", Some("error")));
    }

    #[test]
    fn a_final_error_is_an_answer_with_an_error() {
        let mut pi = pi();
        assert!(pi.read(ERROR).is_empty());
        assert_eq!(pi.read(END), answered("", Some("error")));
        assert!(pi.read(END).is_empty());
    }

    #[test]
    fn thinking_parts_are_not_text() {
        let mut pi = pi();
        let split = r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"ONE"},{"type":"thinking","thinking":"Running exact sleep 4 command"},{"type":"text","text":"TWO"}]}}"#;
        assert_eq!(pi.read(split), answered("ONE\nTWO", None));
    }

    #[test]
    fn save_and_restore_keep_the_queue() {
        let mut original = pi();
        assert_eq!(original.read(STARTED), received("p1"));
        assert_eq!(original.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(original.read(QUEUED_ONE), received("s1"));
        assert_eq!(original.read(QUEUED_TWO), received("s2"));
        assert!(original.read(ERROR).is_empty());
        let mut restored = pi();
        restored.restore(&original.save());
        assert_eq!(restored.read(END), answered("", Some("error")));
        assert_eq!(restored.read(ECHO_ONE), taken("s1"));
        assert_eq!(restored.read(ECHO_TWO), taken("s2"));
        assert!(restored.read(ECHO_TWO).is_empty());
    }

    #[test]
    fn a_restart_mid_run_still_waits_for_pi_to_settle() {
        let mut original = pi();
        assert!(original.read(r#"{"type":"agent_start"}"#).is_empty());
        assert!(!original.settled());
        let mut restored = pi();
        restored.restore(&original.save());
        assert!(!restored.settled(), "running is kept");
        assert!(restored
            .read(r#"{"type":"agent_settled","aborted":false}"#)
            .is_empty());
        assert!(restored.settled());
    }

    #[test]
    fn argv_pi() {
        assert_eq!(argv(None, None, &[]), ["pi", "--mode", "rpc"]);
        assert_eq!(
            argv(
                Some("openai-codex/gpt-5.6-luna"),
                Some("high"),
                &["--x".to_string()]
            ),
            [
                "pi",
                "--mode",
                "rpc",
                "--model",
                "openai-codex/gpt-5.6-luna",
                "--thinking",
                "high",
                "--x"
            ]
        );
    }

    #[test]
    fn seat_args_isolates_personal_and_wires_builtin_mcp_and_skills() {
        let skills = vec![
            PathBuf::from("/state/skills/base"),
            PathBuf::from("/state/seats/r1/skills/local"),
        ];
        assert_eq!(
            seat_args(&[], false),
            [
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
            ]
        );
        assert_eq!(
            seat_args(&skills, true),
            [
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "-e",
                "builtin:mcp",
                "--skill",
                "/state/skills/base",
                "--skill",
                "/state/seats/r1/skills/local",
            ]
        );
    }

    fn step(kind: StepKind) -> Vec<Event> {
        vec![Event::Step(kind)]
    }

    // Captured: pi 1.6.1, 2026-12-04, `--model openai-codex/gpt-5.6-luna --tools bash` (fields not read are
    // trimmed; ids shortened).
    const THINKING: &str = r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"**Planning exact command execution**"}}"#;
    const CALL: &str = r#"{"type":"tool_execution_start","toolCallId":"call_fcef|fc_0490","toolName":"bash","args":{"command":"python3 -c \"print(6*7)\"","timeout":null}}"#;
    const RESULT: &str = r#"{"type":"tool_execution_end","toolCallId":"call_fcef|fc_0490","toolName":"bash","result":{"content":[{"type":"text","text":"42\n"}],"structuredContent":{"output":"42\n","truncated":false,"exit_code":0,"wall_time_seconds":0}},"isError":false,"durationMs":20}"#;
    const TEXT: &str = r#"{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"42"}}"#;
    const SLOW_CALL: &str = r#"{"type":"tool_execution_start","toolCallId":"call_bc0a|fc_0490","toolName":"bash","args":{"command":"python3 -c \"import time; time.sleep(60); print(42)\"","timeout":null}}"#;
    const KILLED: &str = r#"{"type":"tool_execution_end","toolCallId":"call_bc0a|fc_0490","toolName":"bash","result":{"content":[{"type":"text","text":"Command aborted"}],"details":{}},"isError":true,"durationMs":3192}"#;
    const ABORTED: &str = r#"{"type":"turn_end","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"This operation was aborted"},"toolResults":[]}"#;
    const SETTLED: &str = r#"{"type":"agent_settled","aborted":true}"#;
    const ABORT_DONE: &str = r#"{"id":"ab-1","type":"response","command":"abort","success":true}"#;
    const P3: &str = r#"{"id":"p3","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}"#;
    const ECHO_P3: &str = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"What code word did I ask you to remember? Answer with the word only."}]}}"#;

    #[test]
    fn settled_only_between_runs_and_an_end_without_will_retry_is_final() {
        let mut pi = pi();
        assert!(pi.settled());
        assert!(pi.read(r#"{"type":"agent_start"}"#).is_empty());
        assert!(!pi.settled());
        assert!(pi.read(ABORTED).is_empty());
        assert!(!pi.settled());
        assert_eq!(
            pi.read(r#"{"type":"agent_end","messages":[]}"#),
            answered("", Some("aborted"))
        );
        assert!(!pi.settled());
        assert!(pi.read(SETTLED).is_empty());
        assert!(pi.settled());
    }

    #[test]
    fn a_turn_with_thinking_and_a_tool() {
        let mut pi = pi();
        assert_eq!(
            pi.read(THINKING),
            step(StepKind::Thinking {
                text: "Planning exact command execution".into()
            })
        );
        assert_eq!(
            pi.read(CALL),
            step(StepKind::ToolCall {
                tool: "bash".into(),
                label: "python3 -c \"print(6*7)\"".into()
            })
        );
        assert_eq!(
            pi.read(RESULT),
            step(StepKind::ToolResult {
                call: Some(2),
                ok: true,
                size: 3
            })
        );
        assert_eq!(pi.read(TEXT), step(StepKind::Text { text: "42".into() }));
        assert_eq!(pi.body(RESULT, 0).as_deref(), Some("42\n"));
        assert_eq!(pi.body(RESULT, 1), None);
        assert_eq!(pi.body(CALL, 0), None);
    }

    #[test]
    fn an_abort_answered_or_refused() {
        let mut pi = pi();
        let done = r#"{"id":"i1","type":"response","command":"abort","success":true}"#;
        let refused =
            r#"{"id":"i2","type":"response","command":"abort","success":false,"error":"no"}"#;
        assert_eq!(
            pi.read(done),
            [Event::Interrupt {
                marker: "i1".into(),
                error: None
            }]
        );
        assert_eq!(
            pi.read(refused),
            [Event::Interrupt {
                marker: "i2".into(),
                error: Some("no".into())
            }]
        );
    }

    #[test]
    fn a_cleared_queue_withdraws_what_was_accepted_and_not_taken() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        assert_eq!(pi.read(QUEUED_TWO), received("s2"));
        let cleared = r#"{"type":"response","command":"clear_queue","success":true,"data":{"steering":["one","two"],"followUp":[]}}"#;
        assert_eq!(
            pi.read(cleared),
            [
                Event::Withdrawn {
                    marker: "s1".into()
                },
                Event::Withdrawn {
                    marker: "s2".into()
                }
            ]
        );
        // Nothing left to match a later echo to.
        assert_eq!(pi.read(ECHO_ONE), []);
    }

    #[test]
    fn a_turn_aborted_with_a_queue_left_ends_before_pi_takes_what_is_queued() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        assert_eq!(pi.read(ABORTED), []);
        let mut ended = vec![Event::Answered {
            text: String::new(),
            error: Some("aborted".into()),
        }];
        ended.extend(taken("s1"));
        assert_eq!(pi.read(ECHO_ONE), ended);
        assert_eq!(
            pi.read(ONE),
            [Event::Answered {
                text: "ONE".into(),
                error: None
            }]
        );
        assert_eq!(pi.read(END), [], "the aborted turn has had its end");
    }

    #[test]
    fn what_pi_accepted_and_never_took_in_a_run_is_withdrawn_when_it_settles() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        // An abort dropped s1; its clear_queue answer never came.
        assert_eq!(pi.read(ABORTED), []);
        assert_eq!(
            pi.read(END),
            [Event::Answered {
                text: String::new(),
                error: Some("aborted".into())
            }]
        );
        assert_eq!(
            pi.read(SETTLED),
            [Event::Withdrawn {
                marker: "s1".into()
            }]
        );
        // The next prompt's echo is its own.
        let next = r#"{"id":"p2","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}"#;
        assert_eq!(pi.read(next), received("p2"));
        assert_eq!(pi.read(ECHO_ONE), taken("p2"));
    }

    #[test]
    fn a_queue_pi_would_not_clear_is_kept() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        let failed = r#"{"type":"response","command":"clear_queue","success":false,"error":"no"}"#;
        assert_eq!(
            pi.read(failed),
            [Event::Kept {
                marker: "s1".into()
            }]
        );
        // Still pi's: its echo is taken as before.
        assert_eq!(pi.read(ECHO_ONE), taken("s1"));
    }

    #[test]
    fn an_aborted_tool() {
        let mut pi = pi();
        let line = pi.interrupt("ab-1");
        let lines: Vec<Value> = line
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(line.ends_with('\n'));
        assert_eq!(
            lines,
            [
                json!({"id":"ab-1-clear","type":"clear_queue"}),
                json!({"id":"ab-1","type":"abort"})
            ]
        );
        assert_eq!(pi.read(STARTED), received("p1"));
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(SLOW_CALL).len(), 1);
        assert_eq!(
            pi.read(KILLED),
            step(StepKind::ToolResult {
                call: Some(1),
                ok: false,
                size: 15
            })
        );
        assert!(pi.read(ABORTED).is_empty());
        assert_eq!(pi.read(END), answered("", Some("aborted")));
        assert!(pi.read(SETTLED).is_empty());
        // The abort's own response is the interrupt's answer, no receipt, so the next prompt's echo is matched to
        // that prompt.
        assert_eq!(
            pi.read(ABORT_DONE),
            [Event::Interrupt {
                marker: "ab-1".into(),
                error: None
            }]
        );
        assert_eq!(pi.read(P3), received("p3"));
        assert_eq!(pi.read(ECHO_P3), taken("p3"));
    }

    #[test]
    fn context_comes_when_asked_after_a_turn() {
        let mut pi = pi();
        let ask = pi.after_turn();
        assert!(ask.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&ask).unwrap(),
            json!({"type":"get_session_stats"})
        );
        // Trimmed from pi's docs/rpc-commands.md (pi 1.6.1).
        let stats = r#"{"type":"response","command":"get_session_stats","success":true,"data":{"sessionId":"abc123","tokens":{"input":50000,"output":10000,"cacheRead":40000,"cacheWrite":5000,"total":105000},"cost":0.45,"contextUsage":{"tokens":60000,"contextWindow":200000,"percent":30}}}"#;
        assert_eq!(
            pi.read(stats),
            [Event::Context {
                used: 60000,
                window: 200000
            }]
        );
        // Just after a compaction, and with no model or window: nothing to say.
        let compacted = r#"{"type":"response","command":"get_session_stats","success":true,"data":{"contextUsage":{"tokens":null,"contextWindow":200000,"percent":null}}}"#;
        assert!(pi.read(compacted).is_empty());
        let none = r#"{"type":"response","command":"get_session_stats","success":true,"data":{"sessionId":"abc123"}}"#;
        assert!(pi.read(none).is_empty());
        // It is no receipt: the next prompt's echo is matched to that prompt.
        assert_eq!(pi.read(P3), received("p3"));
        assert_eq!(pi.read(ECHO_P3), taken("p3"));
    }

    #[test]
    fn empty_thinking_and_deltas_are_no_steps() {
        let mut pi = pi();
        let empty = r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":""}}"#;
        let delta = r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"4"}}"#;
        assert!(pi.read(empty).is_empty());
        assert!(pi.read(delta).is_empty());
        assert_eq!(pi.read(TEXT), step(StepKind::Text { text: "42".into() }));
    }

    #[test]
    fn labels_by_tool() {
        let cases = [
            (json!({"path": "src/a.rs", "content": "x"}), "src/a.rs"),
            (json!({"pattern": "*.rs", "path": "src"}), "*.rs"),
            (
                json!({"api_key": "secret", "auth_token": "second secret"}),
                "",
            ),
            (json!({}), ""),
        ];
        for (args, want) in cases {
            assert_eq!(harness::tool_label(&args, &MAIN), want, "{args}");
        }
    }

    #[test]
    fn steps_survive_save_and_restore_and_older_saves_still_restore() {
        let mut original = pi();
        original.read(CALL);
        let mut restored = pi();
        restored.restore(&original.save());
        assert_eq!(
            restored.read(RESULT),
            step(StepKind::ToolResult {
                call: Some(1),
                ok: true,
                size: 3
            })
        );
        let mut older = pi();
        older.restore(&Value::String(r#"[["s1"],null]"#.into()));
        assert_eq!(older.read(ECHO_ONE), taken("s1"));
    }

    #[test]
    fn a_prompt_taken_with_no_response_is_the_oldest_written() {
        let mut pi = pi();
        pi.enqueued("p1");
        pi.enqueued("p2");
        assert_eq!(pi.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(pi.read(ONE), answered("ONE", None));
        // Late: not accepted again, so the next echo is p2's.
        assert!(pi.read(STARTED).is_empty());
        assert_eq!(pi.read(ECHO_ONE), taken("p2"));
    }

    #[test]
    fn a_line_dropped_before_it_was_written_is_never_taken() {
        let mut pi = pi();
        let AckMode::Queue(queue) = pi.ack_mode() else {
            panic!("pi tracks the order of queued prompts")
        };
        queue.enqueued("p1");
        queue.enqueued("p2");
        queue.dropped("p1");
        let saved = pi.save();
        assert!(saved.is_object());
        for snapshot in [Value::String(saved.to_string()), saved] {
            let mut restored = Pi::default();
            restored.restore(&snapshot);
            assert_eq!(restored.read(ECHO_PROMPT), taken("p2"));
            assert!(restored.read(ECHO_PROMPT).is_empty());
        }
    }

    #[test]
    fn a_step_or_an_answer_with_no_echo_takes_the_oldest_accepted() {
        let mut pi = pi();
        assert_eq!(pi.read(STARTED), received("p1"));
        let step = pi.read(THINKING);
        assert_eq!(step.first(), taken("p1").first(), "before the step");
        assert_eq!(step.len(), 2);
        assert_eq!(pi.read(ONE), answered("ONE", None));
        // No step at all: the answer is the evidence.
        assert_eq!(pi.read(QUEUED_ONE), received("s1"));
        let mut events = taken("s1");
        events.extend(answered("TWO", None));
        assert_eq!(pi.read(TWO), events);
    }

    #[test]
    fn settling_ends_a_turn_whose_end_was_lost() {
        let settled = |aborted: bool| format!(r#"{{"type":"agent_settled","aborted":{aborted}}}"#);
        // agent_end lost after an abort: the error held from turn_end.
        let mut pi = pi();
        pi.read(STARTED);
        pi.read(ECHO_PROMPT);
        assert!(pi.read(ABORTED).is_empty());
        assert_eq!(pi.read(&settled(true)), answered("", Some("aborted")));
        // turn_end lost too: as pi says the run ended.
        for (aborted, error) in [(true, Some("aborted")), (false, None)] {
            let mut pi = super::Pi::default();
            pi.read(STARTED);
            pi.read(ECHO_PROMPT);
            assert_eq!(pi.read(&settled(aborted)), answered("", error));
        }
        // A turn that ended: nothing more.
        let mut pi = super::Pi::default();
        pi.read(STARTED);
        pi.read(ECHO_PROMPT);
        pi.read(ONE);
        assert!(pi.read(END).is_empty());
        assert!(pi.read(&settled(false)).is_empty());
    }

    #[test]
    fn save_and_restore_keep_what_was_sent_and_the_open_turn() {
        let mut original = pi();
        original.enqueued("p1");
        original.enqueued("p2");
        assert_eq!(original.read(ECHO_PROMPT), taken("p1"));
        let mut restored = pi();
        restored.restore(&original.save());
        assert!(restored.read(STARTED).is_empty(), "p1 was taken");
        assert_eq!(
            restored.read(r#"{"type":"agent_settled","aborted":false}"#),
            answered("", None),
            "its turn is open"
        );
        assert_eq!(restored.read(ECHO_ONE), taken("p2"));
        // Saved before: a run going on has its turn open.
        let mut older = pi();
        older.restore(&Value::String(
            r#"[["s1"],null,{"last":0,"calls":[]},true]"#.into(),
        ));
        assert!(older
            .read(ONE)
            .iter()
            .all(|e| !matches!(e, Event::Taken { .. })));
    }

    #[test]
    fn replayed_marker_drop_and_echo_keep_sent_queue_aligned() {
        let mut p = pi();
        p.enqueued("p1");
        p.enqueued("p2");
        // Replay re-enqueues `p1` at the tail, then withdraws the unsent replay.
        p.enqueued("p1");
        p.dropped("p1");
        assert_eq!(p.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(p.read(ECHO_ONE), taken("p2"));

        // Replay duplicate that stays in `sent` is deduplicated when `p1` is echoed early.
        let mut p2 = pi();
        p2.enqueued("p1");
        p2.enqueued("p2");
        p2.enqueued("p1");
        assert_eq!(p2.read(ECHO_PROMPT), taken("p1"));
        assert_eq!(p2.read(ECHO_ONE), taken("p2"));
    }

    #[test]
    fn choices_lists_pi_thinking_levels() {
        let rows = choices();
        assert!(rows.iter().all(|r| r.kind == HarnessChoiceKind::Effort));
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
    }
}
