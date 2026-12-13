//! claude: the long-lived headless command line.

use atm_core::harness::{
    self, AckMode, Commands, Dialect, Event, InterruptDialect, Setting, Steps, ToolBodyDialect,
    UsageScope,
};
use atm_core::step::StepKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

mod choices;
pub use choices::{choices, choices_checked, fixed_choices};
pub mod subscription;
mod usage;
use usage::Usage;

/// The long-lived headless command line: program first, `extra` last.
pub fn argv(model: Option<&str>, effort: Option<&str>, extra: &[String]) -> Vec<String> {
    // Captured: claude 2.1.334, 2026-12-02. Stays up before any input and between turns;
    // a prompt given as an argument is ignored in this mode.
    // Captured: claude 2.1.336, 2026-12-03. Under `-p` claude starts in Manual mode and denies edits, commands
    // and MCP tools that `--allowedTools` does not name. Every agent runs in a box, and the box decides what it
    // may touch *(owner, 3 Dec)*, so claude skips its own checks. `--dangerously-skip-permissions` rather than
    // `--permission-mode bypassPermissions`: the same flag as agy's, so one search finds both.
    // Captured: claude 2.1.336, 2026-12-03. Thinking blocks carry text only with `--thinking-display summarized`,
    // which `claude --help` does not list; without it they are "" and the trace would show no reasoning.
    let base = [
        "claude",
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--dangerously-skip-permissions",
        "--thinking-display",
        "summarized",
    ];
    let model_args = model.map(|m| ["--model".into(), m.into()]);
    // Captured: claude 2.1.337, 2026-12-05. `--help` lists `--effort`; a stream-json session started
    // with `--effort high` returned a successful `initialize` response.
    let effort_args = effort.map(|e| ["--effort".into(), e.into()]);
    base.iter()
        .map(|s| s.to_string())
        .chain(model_args.into_iter().flatten())
        .chain(effort_args.into_iter().flatten())
        .chain(extra.iter().cloned())
        .collect()
}

/// Extend the stock system prompt with the seat's soul (Claude Code 2.1.337 `--help`).
pub fn soul_args(soul: &str) -> [String; 2] {
    ["--append-system-prompt".into(), soul.into()]
}

/// CLI flags for a seat's isolated MCP config and optional skill plugin folder.
pub fn seat_args(mcp_config: &Path, plugin_dir: Option<&Path>) -> Vec<String> {
    // Captured: claude 2.1.335, 2026-12-03. `--mcp-config <file>` with `--strict-mcp-config`
    // loads only that file and drops personal plugin servers and claude.ai account connectors.
    // `--mcp-config` is variadic and swallows a following bare word, so `--strict-mcp-config`
    // goes immediately after `<file>`. `--plugin-dir <dir>` loads `<dir>/skills/<name>/SKILL.md`
    // (following symlinks) and is omitted when the seat has no skills.
    let mut args = vec![
        "--mcp-config".to_owned(),
        mcp_config.to_string_lossy().into_owned(),
        "--strict-mcp-config".to_owned(),
    ];
    if let Some(dir) = plugin_dir {
        args.push("--plugin-dir".to_owned());
        args.push(dir.to_string_lossy().into_owned());
    }
    args
}

/// An agent without a seat: [`seat_args`] with no MCPs and no skills, naming no file.
pub fn bare_args() -> Vec<String> {
    // Captured: claude 2.1.336, 2026-12-03. `--mcp-config` loads "JSON files or strings" (`claude --help`):
    // the empty config inline, so atmd writes and mounts nothing from its state folder for it.
    vec![
        "--mcp-config".to_owned(),
        r#"{"mcpServers":{}}"#.to_owned(),
        "--strict-mcp-config".to_owned(),
    ]
}

/// What claude's stream-json lines mean to atmd.
// Captured: claude 2.1.334, 2026-12-02. An input line with a `uuid` gets `command_lifecycle`
// lines naming it (`queued` on receipt, `started` when taken, `completed` after the result);
// a turn ends with one `result` line. The same input line works whether or not a turn is running.
// Captured: claude 2.1.336, 2026-12-04. Each content block is an `assistant` line of its own: `thinking`,
// `text`, or `tool_use` (`id`, `name`, `input`). A tool's result is a `tool_result` block (`tool_use_id`,
// `content`, `is_error`) in the next `user` line, which also carries the interrupt's
// "[Request interrupted by user for tool use]" text; a `user` line is never a text step.
#[derive(Default)]
pub struct Claude {
    steps: Steps,
    /// The context window of `model`, from the last `result`.
    window: Option<u64>,
    /// The tokens the latest model call was sent, and its model.
    used: Option<u64>,
    model: Option<String>,
    /// The last context reported, so an unchanged one is not reported again.
    shown: Option<(u64, u64)>,
    /// Candidate from the last top-level assistant message. Only the terminal result can confirm it.
    plan_limit: Option<PlanLimit>,
    /// The model the last `system/init` named, so a change of model mid-run is seen.
    init_model: Option<String>,
    usage: Usage,
}

#[derive(Serialize, Deserialize)]
struct PlanLimit {
    session: String,
    reset_at_ms: Option<u64>,
    #[serde(default)]
    scope: UsageScope,
}

fn named_model(model: &str) -> Option<&str> {
    let model = model.trim();
    (!model.is_empty() && !model.starts_with('<')).then_some(model)
}

/// Allowlisted non-sensitive `rate_limit_info` fields for diagnostics (no tokens or account details).
fn sanitized_rate_limit_info(info: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (key, value) in info.as_object().into_iter().flatten() {
        let kept = match (key.as_str(), value) {
            (
                "status"
                | "rateLimitType"
                | "overageStatus"
                | "overageDisabledReason"
                | "limitScope"
                | "errorCode"
                | "model",
                Value::String(s),
            ) => Value::String(s.chars().take(128).collect()),
            ("isUsingOverage" | "dailyCapPaused", Value::Bool(_))
            | (
                "resetsAt" | "overageResetsAt" | "utilization" | "surpassedThreshold",
                Value::Number(_),
            ) => value.clone(),
            ("memberSpendLimit", v) if !v.is_null() => Value::String("<present>".into()),
            _ => continue,
        };
        out.insert(key.clone(), kept);
    }
    Value::Object(out)
}

fn log_unknown_rate_limit(info: &Value) {
    if let Ok(fields) = serde_json::to_string(&sanitized_rate_limit_info(info)) {
        eprintln!("atm-claude-adapter: unrecognised rateLimitType in refusal: {fields}");
    }
}

// Stream-json schema, Claude Code 2.1.337 (not a live limit capture). The same api_error
// covers account-wide windows, model windows and spend caps.
impl PlanLimit {
    fn from_assistant(v: &Value, current_model: Option<&str>) -> Option<Self> {
        let info = v.get("api_error_params")?.get("rate_limit_info")?;
        if v["is_api_error_message"] != true
            || v["api_error"] != "usage_limit_reached"
            || info["status"] != "rejected"
        {
            return None;
        }
        let Some(window) = info["rateLimitType"].as_str() else {
            log_unknown_rate_limit(info);
            return None;
        };
        let overage_unused = info["isUsingOverage"] == false;
        let reason = info["overageDisabledReason"].as_str();
        // In the captured refusals, denied overage is not the active limit: Claude explicitly
        // says it isn't using overage. Still veto separate spend-cap or policy evidence.
        if info["isUsingOverage"] == true
            || (info["overageStatus"] == "rejected" && !overage_unused)
            || info["dailyCapPaused"] == true
            || !info["memberSpendLimit"].is_null()
            || !info["limitScope"].is_null()
            || !info["errorCode"].is_null()
            || !(info["overageDisabledReason"].is_null()
                || reason == Some("overage_not_provisioned")
                || overage_unused
                    && matches!(reason, Some("out_of_credits" | "org_level_disabled")))
        {
            return None;
        }
        let scope = match window {
            "five_hour" | "seven_day" => UsageScope::Login,
            "seven_day_overage_included" if overage_unused => UsageScope::LoginUnlessModelFull,
            window
                if ["five_hour_", "seven_day_"].iter().any(|prefix| {
                    window.strip_prefix(prefix).is_some_and(|suffix| {
                        !suffix.is_empty() && !suffix.split('_').any(|part| part == "overage")
                    })
                }) =>
            {
                UsageScope::Model(
                    [
                        info.get("model"),
                        v.get("model"),
                        v.get("message").and_then(|message| message.get("model")),
                    ]
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .find_map(named_model)
                    .or(current_model)
                    .map(str::to_owned),
                )
            }
            _ => {
                log_unknown_rate_limit(info);
                return None;
            }
        };
        Some(Self {
            session: v["session_id"].as_str()?.to_owned(),
            scope,
            reset_at_ms: info["resetsAt"]
                .as_u64()
                .and_then(|seconds| seconds.checked_mul(1000)),
        })
    }
}

#[derive(Deserialize)]
struct Saved(
    Steps,
    Option<u64>,
    Option<String>,
    #[serde(default)] Option<PlanLimit>,
    #[serde(default)] Option<String>,
    #[serde(default)] Option<Usage>,
);

// Captured: claude 2.1.336, 2026-12-04. The input key that names what each built-in tool works on, most telling
// first: Bash `command`, Read/Edit/Write `file_path`, NotebookEdit `notebook_path`, Grep/Glob `pattern` (then
// `path`), WebFetch `url`, WebSearch `query`, Task `description`, Skill `skill`.
const MAIN: [&str; 9] = [
    "command",
    "file_path",
    "notebook_path",
    "pattern",
    "path",
    "url",
    "query",
    "description",
    "skill",
];

/// A tool result's body: its text, or its text blocks joined.
fn body(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        _ => content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The content blocks of a line of `kind` (`assistant` or `user`).
fn blocks<'a>(v: &'a Value, kind: &str) -> impl Iterator<Item = &'a Value> {
    (v["type"] == kind)
        .then(|| v.get("message")?.get("content")?.as_array())
        .flatten()
        .into_iter()
        .flatten()
}

impl Dialect for Claude {
    fn ack_mode(&mut self) -> AckMode<'_> {
        AckMode::Receipts
    }

    fn interrupter(&self) -> Option<&dyn InterruptDialect> {
        Some(self)
    }

    fn tool_bodies(&self) -> Option<&dyn ToolBodyDialect> {
        Some(self)
    }

    fn line(&self, marker: &str, text: &str, _busy: bool) -> String {
        let line = json!({
            "type": "user",
            "uuid": marker,
            "message": { "role": "user", "content": text },
        });
        format!("{line}\n")
    }

    fn read(&mut self, line: &str) -> Vec<Event> {
        // Most lines are none of these; skip parsing them.
        if ![
            "command_lifecycle",
            "\"result\"",
            "assistant",
            "tool_result",
            "control_response",
            "conversation_reset",
            "\"init\"",
        ]
        .iter()
        .any(|word| line.contains(word))
        {
            return Vec::new();
        }
        let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let field = |key| v.get(key).and_then(Value::as_str);
        let top_level = v.get("parent_tool_use_id").is_none_or(Value::is_null);
        let event = match field("type") {
            Some("assistant") => {
                self.usage.assistant(&v);
                if top_level {
                    self.plan_limit = PlanLimit::from_assistant(&v, self.current_model());
                }
                return self.said(&v);
            }
            // Captured: claude 2.1.336, 2026-12-04: the interrupt's answer, listing what it cancelled:
            // {"type":"control_response","response":{"subtype":"success","request_id":M,"response":{"still_queued":
            // [],"cancelled":[...]}}}. Refused, claude 2.1.336's own code (not captured): {"subtype":"error",
            // "request_id":M,"error":"..."}. What is `still_queued` it kept, and runs next.
            Some("control_response") => {
                let Some(response) = v.get("response") else {
                    return Vec::new();
                };
                let markers = |list: &str| {
                    response
                        .get("response")
                        .and_then(|data| data.get(list))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                };
                let withdrawn = markers("cancelled")
                    .into_iter()
                    .map(|marker| Event::Withdrawn { marker });
                let kept = markers("still_queued")
                    .into_iter()
                    .map(|marker| Event::Kept { marker });
                let answer = response["request_id"]
                    .as_str()
                    .map(|marker| Event::Interrupt {
                        marker: marker.to_owned(),
                        error: (response["subtype"] != "success").then(|| {
                            response["error"]
                                .as_str()
                                .unwrap_or("claude refused the interrupt")
                                .to_owned()
                        }),
                    });
                return withdrawn.chain(kept).chain(answer).collect();
            }
            Some("user") => return self.results(&v),
            // Captured: claude 2.1.337, 2026-12-05. `/clear` sent as a message: {"type":"conversation_reset",
            // "trigger":"clear","new_conversation_id":...} mid-turn, a new `session_id` on the next `system/init`, then
            // a `result` (success, empty text). The process stays up and the model forgets the conversation.
            Some("conversation_reset") => {
                self.usage = Usage::default();
                Event::Reset
            }
            // Captured: claude 2.1.337, 2026-12-05. Every turn begins with a `system/init` naming the model in full
            // (`claude-haiku-5-5`); after `/model sonnet` the next one names `claude-sonnet-5-5`. The first one seen
            // is the model the agent started on, as atm named it; only a change is news.
            Some("system") if field("subtype") == Some("init") => {
                let Some(model) = field("model").and_then(named_model) else {
                    return Vec::new();
                };
                let before = self.init_model.replace(model.to_owned());
                match before {
                    Some(before) if before != model => Event::Setting(Setting::Model(model.into())),
                    _ => return Vec::new(),
                }
            }
            Some("command_lifecycle") => {
                let marker = field("command_uuid").map(str::to_string);
                match (field("state"), marker) {
                    (Some("queued"), Some(marker)) => Event::Received { marker },
                    (Some("started"), Some(marker)) => {
                        self.plan_limit = None;
                        Event::Taken { marker }
                    }
                    // Captured: claude 2.1.336, 2026-12-04 (capture-interrupt-slip.md, second run): each input an
                    // interrupt drops gets `cancelled`, besides the control_response's list; so may one already
                    // taken, once its turn has ended, which matches nothing written and is passed over.
                    (Some("cancelled"), Some(marker)) => Event::Withdrawn { marker },
                    _ => return Vec::new(),
                }
            }
            Some("result") if top_level => {
                let plan_limit = self.plan_limit.take();
                let usage = self.usage.result(&v, self.init_model.as_deref());
                if let Some(window) = self.model.as_deref().and_then(|model| {
                    v.get("modelUsage")?
                        .get(model)?
                        .get("contextWindow")?
                        .as_u64()
                }) {
                    self.window = Some(window);
                }
                let subtype = field("subtype").unwrap_or_default();
                let is_error = v.get("is_error").and_then(Value::as_bool) == Some(true);
                let failed = is_error || subtype != "success";
                // Captured: claude 2.1.336, 2026-12-03. An interrupted turn's `result` is `error_during_execution`,
                // as other failures are; its `terminal_reason` says it was aborted: `aborted_tools` mid-tool,
                // `aborted_streaming` mid-text.
                let aborted =
                    field("terminal_reason").is_some_and(|reason| reason.starts_with("aborted"));
                if let Some(limit) = plan_limit.filter(|l| {
                    is_error
                        && !aborted
                        && field("api_error") == Some("usage_limit_reached")
                        && field("session_id") == Some(l.session.as_str())
                }) {
                    let end = Event::UsageLimit {
                        scope: limit.scope,
                        reset_at_ms: limit.reset_at_ms,
                    };
                    return self
                        .context()
                        .into_iter()
                        .chain(usage)
                        .chain([end])
                        .collect();
                }
                let answered = Event::Answered {
                    text: field("result").unwrap_or_default().to_string(),
                    error: failed.then(|| {
                        if aborted {
                            harness::ABORTED.to_string()
                        } else {
                            subtype.to_string()
                        }
                    }),
                };
                return self
                    .context()
                    .into_iter()
                    .chain(usage)
                    .chain([answered])
                    .collect();
            }
            _ => return Vec::new(),
        };
        vec![event]
    }

    // Captured: claude 2.1.337, 2026-12-05 (claude-headless-probe). Headless claude runs `/clear`, `/compact [note]`,
    // `/model [name]` and `/effort [level]` itself when a message is the bare text; other built-ins answer too.
    fn commands(&self) -> Commands {
        Commands::All
    }

    fn current_model(&self) -> Option<&str> {
        self.init_model.as_deref().and_then(named_model)
    }

    // Captured: claude 2.1.337, 2026-12-05. `/effort low` answers "Set effort level to low (this session only): ...",
    // and `/effort bogus` "Unknown option: bogus. ...", both as a `result` with subtype success. The effort is named
    // nowhere else (not in `system/init`), so only this wording tells; if it changes, the effort shown stays as it was.
    fn setting(&self, command: &str, reply: &str) -> Option<Setting> {
        let level = command.strip_prefix("/effort ")?.trim();
        (!level.contains(char::is_whitespace) && reply.starts_with("Set effort level to "))
            .then(|| Setting::Effort(level.to_owned()))
    }

    fn joined_mid_run(&mut self) {
        self.usage = Usage::unknown_baseline();
    }

    fn save(&self) -> Value {
        json!([
            self.steps,
            self.window,
            self.model,
            self.plan_limit,
            self.init_model,
            self.usage
        ])
    }

    fn restore(&mut self, saved: &Value) {
        let state = harness::snapshot(saved);
        if state.is_array() {
            if let Ok(Saved(steps, window, model, limit, init_model, usage)) =
                serde_json::from_value(state.into_owned())
            {
                (self.steps, self.window, self.model, self.plan_limit) =
                    (steps, window, model, limit);
                self.init_model = init_model;
                self.usage = usage.unwrap_or_else(Usage::unknown_baseline);
            }
        } else if let Ok(steps) = serde_json::from_value(state.into_owned()) {
            // Saved before context.
            self.steps = steps;
            self.plan_limit = None;
            self.usage = Usage::unknown_baseline();
        }
    }
}

impl InterruptDialect for Claude {
    fn interrupt(&self, marker: &str) -> String {
        // Captured: claude 2.1.336, 2026-12-04. Answered by a `control_response` naming `request_id`. Mid-tool it kills
        // the tool, and the turn's `result` is `error_during_execution` (`terminal_reason` `aborted_tools`, or
        // `aborted_streaming` mid-text); claude stays up and the next prompt has the context. When idle, claude
        // answers `success` and does nothing.
        // Captured: claude 2.1.336, 2026-12-04. A plain interrupt leaves the messages claude has queued and not taken
        // (`still_queued` in its answer), and claude starts the first of them at once. With `cancel_queued: true`
        // (system/init `capabilities` has `interrupt_cancel_queued_v1`) they are cancelled with the turn and listed
        // in the answer's `cancelled`.
        let line = json!({
            "type": "control_request",
            "request_id": marker,
            "request": { "subtype": "interrupt", "cancel_queued": true },
        });
        format!("{line}\n")
    }
}

impl ToolBodyDialect for Claude {
    fn body(&self, line: &str, nth: usize) -> Option<String> {
        let v: Value = serde_json::from_str(line).ok()?;
        let result = blocks(&v, "user")
            .filter(|block| block["type"] == "tool_result")
            .nth(nth)?;
        Some(body(&result["content"]))
    }
}

impl Claude {
    /// How full the context is, when known and not yet reported.
    // Captured: claude 2.1.336, 2026-12-04. Each `assistant` line's `message.usage` holds what that model call was
    // sent: `input_tokens`, `cache_creation_input_tokens` and `cache_read_input_tokens`. Its `output_tokens` is a
    // partial streaming count, so it is left out. The window is only in the turn's `result`:
    // `modelUsage.<model>.contextWindow`, keyed by the `message.model` of the assistant lines. A subagent's lines
    // (`parent_tool_use_id` set) are its own context, not the agent's (not captured).
    fn context(&mut self) -> Option<Event> {
        let now = (self.used?, self.window?);
        if self.shown == Some(now) {
            return None;
        }
        self.shown = Some(now);
        Some(Event::Context {
            used: now.0,
            window: now.1,
        })
    }

    /// The steps in an `assistant` line, then how full the context is.
    fn said(&mut self, v: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        for block in blocks(v, "assistant") {
            let text = |key: &str| {
                block[key]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
            };
            let event = match block["type"].as_str() {
                Some("thinking") => text("thinking").map(|text| StepKind::Thinking { text }),
                Some("text") => text("text").map(|text| StepKind::Text { text }),
                Some("tool_use") => {
                    let id = block["id"].as_str().unwrap_or_default();
                    let tool = block["name"].as_str().unwrap_or_default().to_owned();
                    events.push(self.steps.call(
                        id,
                        tool,
                        harness::tool_label(&block["input"], &MAIN),
                    ));
                    None
                }
                _ => None,
            };
            events.extend(event.map(|kind| self.steps.step(kind)));
        }
        if v.get("parent_tool_use_id")
            .is_some_and(|parent| !parent.is_null())
        {
            return events;
        }
        let Some(message) = v.get("message") else {
            return events;
        };
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            return events;
        };
        let sent = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ];
        self.used = sent
            .into_iter()
            .filter_map(|key| usage.get(key).and_then(Value::as_u64))
            .try_fold(0, u64::checked_add);
        self.model = message
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        events.extend(self.context());
        events
    }

    /// The tool results in a `user` line.
    fn results(&mut self, v: &Value) -> Vec<Event> {
        blocks(v, "user")
            .filter(|block| block["type"] == "tool_result")
            .map(|block| {
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                let ok = block["is_error"].as_bool() != Some(true);
                let size = body(&block["content"]).len() as u64;
                self.steps.result(id, ok, size)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::harness::TurnUsage;

    fn turn_reports(claude: &mut Claude, lines: &str) -> Vec<TurnUsage> {
        let mut reports = Vec::new();
        for line in lines.lines() {
            let events = claude.read(line);
            for (index, event) in events.iter().enumerate() {
                if let Event::TurnUsage(usage) = event {
                    assert!(matches!(
                        events.get(index + 1),
                        Some(Event::Answered { .. })
                    ));
                    reports.push(usage.clone());
                }
            }
            // A daemon restart can occur in the middle of the stream, even between blocks of one call.
            let mut restored = Claude::default();
            restored.restore(&claude.save());
            *claude = restored;
        }
        reports
    }

    #[test]
    fn per_turn_tokens_and_cumulative_cost_with_an_agent_tool() {
        // Claude 2.1.337, 2026-12-07. Session, message and task IDs are aliases; text/settings elided.
        let reports = turn_reports(
            &mut Claude::default(),
            include_str!("../tests/fixtures/turn-usage.jsonl"),
        );
        assert_eq!(reports.len(), 3);
        assert_eq!(
            (reports[0].calls, reports[0].input, reports[0].output),
            (Some(1), Some(2), Some(3))
        );
        assert_eq!(
            (
                reports[1].calls,
                reports[1].cache_read,
                reports[1].cache_write
            ),
            (Some(1), Some(15_292), Some(9_184))
        );
        assert_eq!(reports[0].sub_tokens, None);
        assert_eq!(reports[1].sub_tokens, None);
        let delegated = &reports[2];
        assert_eq!(
            delegated.calls,
            Some(2),
            "two assistant blocks of call3 count once"
        );
        assert_eq!(delegated.sub_tokens, Some(15_270));
        assert_eq!(delegated.input, Some(4));
        assert_eq!(delegated.cache_read, Some(44_311));
        assert_eq!(delegated.cache_write, Some(5_289));
        assert_eq!(delegated.output, Some(252));
        assert_eq!(delegated.context, Some(25_060));
        assert_eq!(delegated.model.as_deref(), Some("claude-haiku-5-5"));
        for (report, cost) in reports.iter().zip([0.00166154, 0.00199142, 0.003537135]) {
            assert!((report.cost.unwrap() - cost).abs() < 1e-12);
        }
    }

    #[test]
    fn background_subagent_tokens_follow_the_cost_across_turns() {
        let reports = turn_reports(
            &mut Claude::default(),
            include_str!("../tests/fixtures/background-usage.jsonl"),
        );
        assert_eq!(reports.len(), 2);
        assert_eq!(
            (reports[0].calls, reports[0].sub_tokens),
            (Some(2), Some(13_785))
        );
        assert_eq!(
            (reports[1].calls, reports[1].sub_tokens),
            (Some(1), Some(33_391))
        );
        assert!((reports[1].cost.unwrap() - 0.001216145).abs() < 1e-12);
    }

    #[test]
    fn clear_resets_the_cost_without_reporting_usage_of_its_own() {
        let reports = turn_reports(
            &mut Claude::default(),
            include_str!("../tests/fixtures/clear-usage.jsonl"),
        );
        assert_eq!(reports.len(), 3, "only the model turns report usage");
        for (report, cost) in reports.iter().zip([0.0001993, 0.00024646, 0.00208115]) {
            assert!((report.cost.unwrap() - cost).abs() < 1e-12);
        }
    }

    #[test]
    fn a_missing_cost_breaks_the_baseline_and_nested_results_do_not_change_it() {
        let mut claude = Claude::default();
        let result = |cost: Option<f64>| {
            json!({"type":"result","subtype":"success","session_id":"s1","total_cost_usd":cost})
                .to_string()
        };
        assert_eq!(
            turn_reports(&mut claude, &result(Some(1.0)))[0].cost,
            Some(1.0)
        );
        assert!(claude
            .read(r#"{"type":"result","parent_tool_use_id":"tool1","total_cost_usd":50}"#)
            .is_empty());
        assert_eq!(
            turn_reports(&mut claude, &result(Some(2.0)))[0].cost,
            Some(1.0)
        );
        assert!(turn_reports(&mut claude, &result(None)).is_empty());
        assert!(turn_reports(&mut claude, &result(Some(4.0))).is_empty());
        assert_eq!(
            turn_reports(&mut claude, &result(Some(5.0)))[0].cost,
            Some(1.0)
        );
    }

    #[test]
    fn a_daemon_joining_after_an_unknown_prefix_does_not_charge_it() {
        let mut claude = Claude::default();
        claude.joined_mid_run();
        let reports = turn_reports(
            &mut claude,
            include_str!("../tests/fixtures/turn-usage.jsonl"),
        );
        assert_eq!(reports[0].cost, None);
        assert!((reports[1].cost.unwrap() - 0.00199142).abs() < 1e-12);
    }

    #[test]
    fn argv_claude() {
        let base = [
            "claude",
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--dangerously-skip-permissions",
            "--thinking-display",
            "summarized",
        ];
        assert_eq!(argv(None, None, &[]), base);
        let full = argv(Some("opus"), Some("high"), &["--x".to_string()]);
        assert_eq!(full[..base.len()], base);
        assert_eq!(
            full[base.len()..],
            ["--model", "opus", "--effort", "high", "--x"]
        );
    }

    #[test]
    fn seat_args_puts_strict_flag_after_mcp_config_and_adds_plugin_dir_only_when_present() {
        let mcp = Path::new("/state/agents/r1/seat-runtime/mcp.json");
        let plugin = Path::new("/state/agents/r1/seat-runtime/claude-plugin");

        assert_eq!(
            seat_args(mcp, None),
            [
                "--mcp-config",
                "/state/agents/r1/seat-runtime/mcp.json",
                "--strict-mcp-config",
            ]
        );
        assert_eq!(
            seat_args(mcp, Some(plugin)),
            [
                "--mcp-config",
                "/state/agents/r1/seat-runtime/mcp.json",
                "--strict-mcp-config",
                "--plugin-dir",
                "/state/agents/r1/seat-runtime/claude-plugin",
            ]
        );
    }

    fn read_all(lines: &[&str]) -> Vec<Event> {
        let mut claude = Claude::default();
        lines.iter().flat_map(|l| claude.read(l)).collect()
    }

    // Captured: claude 2.1.334, 2026-12-02 (run A, other fields trimmed).
    #[test]
    fn queued_then_started_then_result() {
        let events = read_all(&[
            r#"{"type":"command_lifecycle","command_uuid":"u1","state":"queued"}"#,
            r#"{"type":"command_lifecycle","command_uuid":"u1","state":"started"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"4\nFIRST DONE","user_message_uuids":["u1"]}"#,
        ]);
        assert_eq!(
            events,
            [
                Event::Received {
                    marker: "u1".into()
                },
                Event::Taken {
                    marker: "u1".into()
                },
                Event::Answered {
                    text: "4\nFIRST DONE".into(),
                    error: None
                },
            ]
        );
    }

    #[test]
    fn an_input_cancelled_at_an_interrupt_is_withdrawn() {
        let events = read_all(&[
            r#"{"type":"command_lifecycle","command_uuid":"u2","state":"queued"}"#,
            r#"{"type":"command_lifecycle","command_uuid":"u2","state":"cancelled"}"#,
        ]);
        assert_eq!(
            events,
            [
                Event::Received {
                    marker: "u2".into()
                },
                Event::Withdrawn {
                    marker: "u2".into()
                },
            ]
        );
    }

    // Captured: claude 2.1.337, 2026-12-05, other fields trimmed.
    #[test]
    fn a_clear_resets_the_conversation() {
        let events = read_all(&[
            r#"{"type":"conversation_reset","trigger":"clear","new_conversation_id":"c2"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#,
        ]);
        assert_eq!(
            events,
            [
                Event::Reset,
                Event::Answered {
                    text: String::new(),
                    error: None
                }
            ]
        );
    }

    #[test]
    fn a_new_model_is_the_one_the_next_init_names() {
        let init =
            |model: &str| format!(r#"{{"type":"system","subtype":"init","model":"{model}"}}"#);
        let mut claude = Claude::default();
        assert_eq!(claude.read(&init("claude-haiku-5-5")), []);
        assert_eq!(claude.read(&init("claude-haiku-5-5")), []);
        let saved = claude.save();
        let mut claude = Claude::default();
        claude.restore(&saved);
        assert_eq!(
            claude.read(&init("claude-sonnet-5-5")),
            [Event::Setting(Setting::Model("claude-sonnet-5-5".into()))]
        );
        assert_eq!(claude.read(&init("claude-sonnet-5-5")), []);
    }

    #[test]
    fn an_effort_changes_only_when_claude_confirms_it() {
        let claude = Claude::default();
        let set = |command, reply| claude.setting(command, reply);
        assert_eq!(
            set(
                "/effort low",
                "Set effort level to low (this session only): Quick"
            ),
            Some(Setting::Effort("low".into()))
        );
        assert_eq!(
            set("/effort bogus", "Unknown option: bogus. Options: low"),
            None
        );
        assert_eq!(set("/effort", "Usage: /effort <low|medium>"), None);
        assert_eq!(
            set("/effort ultracode on", "Set effort level to ultracode"),
            None
        );
        assert_eq!(set("/model sonnet", "Set effort level to x"), None);
    }

    #[test]
    fn a_failed_turn() {
        let events = read_all(&[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"user_message_uuids":["u1"]}"#,
        ]);
        assert_eq!(
            events,
            [Event::Answered {
                text: String::new(),
                error: Some("error_during_execution".into())
            }]
        );
    }

    // Synthetic stream-json fixtures using the 2.1.337 SDK schema, not a live exhausted login.
    // `usage_limit_reached` covers spend caps as well as plan windows: the typed result alone is insufficient.
    const LIMIT_RESULT: &str = r#"{"type":"result","session_id":"s","subtype":"success","is_error":true,"api_error":"usage_limit_reached"}"#;
    const LIMIT_INIT: &str =
        r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-opus-4-8"}"#;

    fn limit_assistant(info: Value) -> Value {
        json!({"type":"assistant","session_id":"s","parent_tool_use_id":null,"is_api_error_message":true,
            "api_error":"usage_limit_reached","api_error_params":{"rate_limit_info":info}})
    }

    #[test]
    fn terminal_plan_limit_is_not_an_http_rate_limit() {
        let refusal = limit_assistant(
            json!({"status":"rejected","rateLimitType":"five_hour","resetsAt":1800000000u64}),
        );
        let mut cli = Claude::default();
        assert!(cli.read(&refusal.to_string()).is_empty()); // Not yet a turn end.
        let mut restored = Claude::default();
        let mut saved = cli.save();
        saved[3].as_object_mut().unwrap().remove("scope"); // Before scoped limits existed.
        restored.restore(&saved);
        assert_eq!(
            restored.read(LIMIT_RESULT),
            [Event::UsageLimit {
                scope: UsageScope::Login,
                reset_at_ms: Some(1_800_000_000_000),
            }]
        );
        let ordinary = Claude::default().read(LIMIT_RESULT);
        assert!(matches!(
            &ordinary[..],
            [Event::Answered { error: Some(_), .. }]
        ));
        assert_eq!(
            restored.read(LIMIT_RESULT),
            ordinary,
            "no stale reset on a later turn"
        );
        for reset in [Value::Null, json!(u64::MAX)] {
            let msg = limit_assistant(
                json!({"status":"rejected","rateLimitType":"seven_day","resetsAt":reset}),
            );
            assert_eq!(
                read_all(&[&msg.to_string(), LIMIT_RESULT]),
                [Event::UsageLimit {
                    scope: UsageScope::Login,
                    reset_at_ms: None
                }]
            );
        }
    }

    #[test]
    fn terminal_plan_windows_when_overage_is_unavailable() {
        // Sanitized rate_limit_info from Claude 2.1.319–2.1.337 assistant transcripts'
        // apiErrorParams, wrapped in the SDK stream-json envelope. Not stream captures.
        let read = |info| read_all(&[LIMIT_INIT, &limit_assistant(info).to_string(), LIMIT_RESULT]);
        let ordinary = Claude::default().read(LIMIT_RESULT);
        for (fixture, reset, scope) in [
            (
                include_str!("../tests/fixtures/claude-weekly-overage-exhausted.json"),
                1_795_986_000_000,
                UsageScope::LoginUnlessModelFull,
            ),
            (
                include_str!("../tests/fixtures/claude-five-hour-overage-disabled.json"),
                1_795_867_800_000,
                UsageScope::Login,
            ),
            (
                include_str!("../tests/fixtures/claude-weekly-out-of-credits.json"),
                1_794_171_600_000,
                UsageScope::Login,
            ),
        ] {
            let info: Value = serde_json::from_str(fixture).unwrap();
            let exhausted = [Event::UsageLimit {
                scope,
                reset_at_ms: Some(reset),
            }];
            assert_eq!(read(info.clone()), exhausted, "{info}");
            let mut partial = info.clone();
            for key in ["overageStatus", "overageDisabledReason"] {
                partial.as_object_mut().unwrap().remove(key);
                assert_eq!(read(partial.clone()), exhausted);
            }
            for (key, value) in [
                ("isUsingOverage", json!(true)),
                ("isUsingOverage", Value::Null),
                ("dailyCapPaused", json!(true)),
                ("memberSpendLimit", json!({})),
                ("limitScope", json!("organization")),
                ("errorCode", json!("spend_cap")),
                ("overageDisabledReason", json!("org_level_disabled_until")),
                ("rateLimitType", json!("overage")),
            ] {
                let mut ambiguous = info.clone();
                ambiguous[key] = value;
                assert_eq!(read(ambiguous), ordinary, "{key} with {info}");
            }
        }
    }

    #[test]
    fn terminal_plan_limit_can_apply_to_one_model() {
        let mut msg =
            limit_assistant(json!({"status":"rejected","rateLimitType":"seven_day_opus"}));
        msg["message"] = json!({"model":"<synthetic>"});
        let mut cli = Claude::default();
        let initial =
            r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-haiku-5-5"}"#;
        assert!(cli.read(initial).is_empty());
        // After /model, the next init names the new model. The refusal must not use the launch model.
        assert_eq!(
            cli.read(LIMIT_INIT),
            [Event::Setting(Setting::Model("claude-opus-4-8".into()))]
        );
        assert!(cli
            .read(r#"{"type":"system","subtype":"init","session_id":"s"}"#)
            .is_empty());
        assert!(cli.read(&msg.to_string()).is_empty()); // Wait for the terminal result.
        let mut restored = Claude::default();
        restored.restore(&cli.save());
        assert_eq!(
            restored.read(LIMIT_RESULT),
            [Event::UsageLimit {
                scope: UsageScope::Model(Some("claude-opus-4-8".into())),
                reset_at_ms: None,
            }]
        );
        assert_eq!(
            read_all(&[&msg.to_string(), LIMIT_RESULT]),
            [Event::UsageLimit {
                scope: UsageScope::Model(None),
                reset_at_ms: None,
            }],
            "a synthetic model is not a usable model name"
        );

        let mut msg = limit_assistant(
            json!({"status":"rejected","rateLimitType":"seven_day_new_model","resetsAt":1800000000u64,
                "overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false}),
        );
        msg["message"] = json!({"model":"claude-new-model"});
        assert_eq!(
            read_all(&[LIMIT_INIT, &msg.to_string(), LIMIT_RESULT]),
            [Event::UsageLimit {
                scope: UsageScope::Model(Some("claude-new-model".into())),
                reset_at_ms: Some(1_800_000_000_000),
            }]
        );
    }

    #[test]
    fn terminal_plan_limit_requires_matching_top_level_plan_evidence() {
        let ordinary = Claude::default().read(LIMIT_RESULT);
        for info in [
            json!({"status":"allowed_warning","rateLimitType":"five_hour"}),
            json!({"status":"rejected","rateLimitType":"overage"}),
            json!({"status":"rejected","rateLimitType":"five_hour_overage_included","isUsingOverage":false}),
            json!({"status":"rejected","rateLimitType":"seven_day_opus_overage","isUsingOverage":false}),
            json!({"status":"rejected","rateLimitType":"five_hour","dailyCapPaused":true}),
            json!({"status":"rejected","rateLimitType":"seven_day","memberSpendLimit":{}}),
            json!({"status":"rejected","rateLimitType":"seven_day","overageDisabledReason":"org_level_disabled"}),
            json!({"status":"rejected","rateLimitType":"five_hour","overageStatus":"rejected"}),
            json!({"status":"rejected","rateLimitType":"seven_day_overage_included"}),
            json!({"status":"rejected","rateLimitType":"unknown"}),
            json!({"status":"rejected"}),
        ] {
            assert_eq!(
                read_all(&[
                    LIMIT_INIT,
                    &limit_assistant(info.clone()).to_string(),
                    LIMIT_RESULT
                ]),
                ordinary,
                "{info}"
            );
        }
        for (key, value) in [
            ("isUsingOverage", json!(true)),
            ("overageStatus", json!("rejected")),
            ("dailyCapPaused", json!(true)),
            ("memberSpendLimit", json!({})),
            ("limitScope", json!("organization")),
            ("errorCode", json!("spend_cap")),
            ("overageDisabledReason", json!("org_level_disabled_until")),
        ] {
            let mut info = json!({"status":"rejected","rateLimitType":"seven_day_opus"});
            info[key] = value;
            assert_eq!(
                read_all(&[LIMIT_INIT, &limit_assistant(info).to_string(), LIMIT_RESULT]),
                ordinary,
                "{key} must still guard a model window"
            );
        }
        let info = json!({"status":"rejected","rateLimitType":"seven_day"});
        let msg = limit_assistant(info.clone());
        for changed in [
            json!({"parent_tool_use_id":"subtool"}),
            json!({"session_id":"other"}),
            json!({"type":"rate_limit_event","rate_limit_info":info}),
            json!({"type":"user"}),
            json!({"is_api_error_message":false}),
        ] {
            let mut unrelated = msg.clone();
            unrelated
                .as_object_mut()
                .unwrap()
                .extend(changed.as_object().unwrap().clone());
            assert_eq!(read_all(&[&unrelated.to_string(), LIMIT_RESULT]), ordinary);
        }
        let mut cli = Claude::default();
        for result in [
            r#"{"type":"result","session_id":"s","subtype":"success","is_error":false,"result":"usage_limit_reached"}"#,
            r#"{"type":"result","session_id":"s","is_error":true,"api_error_status":429}"#,
            r#"{"type":"result","session_id":"s","is_error":true,"api_error":"overloaded"}"#,
            r#"{"type":"result","session_id":"s","api_error":"usage_limit_reached"}"#,
            r#"{"type":"result","session_id":"s","subtype":"error_during_execution","terminal_reason":"aborted_tools","is_error":true,"api_error":"usage_limit_reached"}"#,
        ] {
            cli.read(&msg.to_string());
            assert_eq!(cli.read(result), Claude::default().read(result));
            assert_eq!(cli.read(LIMIT_RESULT), ordinary);
        }
        cli.read(&msg.to_string());
        cli.read(TEXT); // recovered before the terminal result: the old refusal no longer describes it
        assert_eq!(cli.read(LIMIT_RESULT), ordinary);
        cli.read(&msg.to_string());
        cli.read(r#"{"type":"command_lifecycle","command_uuid":"new","state":"started"}"#);
        assert_eq!(
            cli.read(LIMIT_RESULT),
            ordinary,
            "lost result between prompts"
        );
    }

    #[test]
    fn sanitized_rate_limit_info_keeps_allowlisted_fields_and_drops_secrets() {
        let info = json!({
            "status": "rejected", "rateLimitType": "five_hour_overage_included",
            "resetsAt": 1795986000u64, "overageStatus": "rejected",
            "overageDisabledReason": "out_of_credits", "isUsingOverage": false,
            "memberSpendLimit": {"memberId": "mem_private", "limitCents": 1234},
            "access_token": "tok_private", "account_id": "acct_private",
            "email": "ada@example.test", "message": "private free text",
        });
        assert_eq!(
            sanitized_rate_limit_info(&info),
            json!({
                "status": "rejected", "rateLimitType": "five_hour_overage_included",
                "resetsAt": 1795986000u64, "overageStatus": "rejected",
                "overageDisabledReason": "out_of_credits", "isUsingOverage": false,
                "memberSpendLimit": "<present>",
            })
        );
        let wrong = json!({"status": ["x"], "isUsingOverage": "no", "resetsAt": "soon", "memberSpendLimit": null});
        assert_eq!(sanitized_rate_limit_info(&wrong), json!({}));
    }

    #[test]
    fn completed_and_other_lines_are_ignored() {
        let events = read_all(&[
            r#"{"type":"command_lifecycle","command_uuid":"u1","state":"completed"}"#,
            r#"{"type":"system","subtype":"init","session_id":"s1","tools":[]}"#,
            // Passes the `"result"` prefilter, so the type check is what ignores it.
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":"result"}}}"#,
            "Error: something went wrong on stderr",
            "",
        ]);
        assert_eq!(events, []);
    }

    #[test]
    fn an_interrupt_withdraws_what_it_cancelled() {
        let events = read_all(&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"int-1","response":{"still_queued":[],"cancelled":["u2","u3"]}}}"#,
        ]);
        assert_eq!(
            events,
            [
                Event::Withdrawn {
                    marker: "u2".into()
                },
                Event::Withdrawn {
                    marker: "u3".into()
                },
                Event::Interrupt {
                    marker: "int-1".into(),
                    error: None
                }
            ]
        );
    }

    #[test]
    fn an_interrupt_answered_or_refused() {
        let events = read_all(&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"int-1","response":{"still_queued":[]}}}"#,
            r#"{"type":"control_response","response":{"subtype":"error","request_id":"int-2","error":"no"}}"#,
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"int-3","response":{"still_queued":["u-7"],"cancelled":["u-6"]}}}"#,
        ]);
        assert_eq!(
            events,
            [
                Event::Interrupt {
                    marker: "int-1".into(),
                    error: None
                },
                Event::Interrupt {
                    marker: "int-2".into(),
                    error: Some("no".into())
                },
                Event::Withdrawn {
                    marker: "u-6".into()
                },
                Event::Kept {
                    marker: "u-7".into()
                },
                Event::Interrupt {
                    marker: "int-3".into(),
                    error: None
                }
            ]
        );
    }

    #[test]
    fn line_shape() {
        let text = "say \"hi\"\nthen\tstop\\";
        let line = Claude::default().line("u-42", text, true);
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "user");
        assert_eq!(v["uuid"], "u-42");
        assert_eq!(v["message"]["role"], "user");
        assert_eq!(v["message"]["content"], text);
    }

    fn step(kind: StepKind) -> Event {
        Event::Step(kind)
    }

    // Captured: claude 2.1.336, 2026-12-04, `--model haiku --thinking-display summarized` (fields not read are
    // trimmed).
    const THINKING: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"I'm going to run the bash command the user asked for."}]}}"#;
    const CALL: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_01PR","name":"Bash","input":{"command":"python3 -c \"print(6*7)\"","description":"Run python3 one-liner printing 6*7"}}]}}"#;
    const RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01PR","content":"42","is_error":false}]},"tool_use_result":{"stdout":"42","stderr":"","interrupted":false}}"#;
    const TEXT: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"The output is `42`."}]}}"#;
    const SLOW_CALL: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_015p","name":"Bash","input":{"command":"python3 -c \"import time; time.sleep(60); print(42)\""}}]}}"#;
    const STOPPED: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_015p","content":"The user doesn't want to proceed with this tool use.","is_error":true}]}}"#;
    const INTERRUPTED: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
    const ABORTED: &str = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_tools"}"#;

    #[test]
    fn a_turn_with_thinking_and_a_tool() {
        let events = read_all(&[THINKING, CALL, RESULT, TEXT]);
        assert_eq!(
            events,
            [
                step(StepKind::Thinking {
                    text: "I'm going to run the bash command the user asked for.".into()
                }),
                step(StepKind::ToolCall {
                    tool: "Bash".into(),
                    label: "python3 -c \"print(6*7)\"".into()
                }),
                step(StepKind::ToolResult {
                    call: Some(2),
                    ok: true,
                    size: 2
                }),
                step(StepKind::Text {
                    text: "The output is `42`.".into()
                }),
            ]
        );
    }

    #[test]
    fn an_interrupted_tool() {
        let mut claude = Claude::default();
        let line = claude.interrupter().unwrap().interrupt("int-1");
        assert!(line.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"type":"control_request","request_id":"int-1",
                   "request":{"subtype":"interrupt","cancel_queued":true}})
        );
        let events: Vec<_> = [SLOW_CALL, STOPPED, INTERRUPTED, ABORTED]
            .iter()
            .flat_map(|l| claude.read(l))
            .collect();
        assert_eq!(
            events,
            [
                step(StepKind::ToolCall {
                    tool: "Bash".into(),
                    label: "python3 -c \"import time; time.sleep(60); print(42)\"".into()
                }),
                step(StepKind::ToolResult {
                    call: Some(1),
                    ok: false,
                    size: 52
                }),
                Event::Answered {
                    text: String::new(),
                    error: Some(harness::ABORTED.into())
                },
            ]
        );
    }

    #[test]
    fn empty_thinking_is_no_step() {
        // Captured: claude 2.1.336, 2026-12-03: without `--thinking-display summarized`.
        let empty = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"x"}]}}"#;
        assert_eq!(read_all(&[empty]), []);
    }

    #[test]
    fn labels_by_tool() {
        let cases = [
            (
                json!({"file_path": "/a/b.rs", "old_string": "x"}),
                "/a/b.rs",
            ),
            (json!({"pattern": "fn main", "path": "src"}), "fn main"),
            (
                json!({"url": "https://example.com", "prompt": "p"}),
                "https://example.com",
            ),
            (
                json!({"api_key": "private", "auth_token": "private", "other": "unrecognized"}),
                "",
            ),
            (
                json!({"command": "cargo test \\\n  --workspace"}),
                "cargo test \\",
            ),
            (json!({}), ""),
        ];
        for (input, want) in cases {
            assert_eq!(harness::tool_label(&input, &MAIN), want, "{input}");
        }
    }

    #[test]
    fn results_are_matched_by_id_and_bodies_read_back() {
        let both = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b","content":[{"type":"text","text":"one"},{"type":"image"},{"type":"text","text":"two"}]},{"type":"tool_result","tool_use_id":"a","content":"aa","is_error":true}]}}"#;
        let calls = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Read","input":{"file_path":"x"}},{"type":"tool_use","id":"b","name":"Read","input":{"file_path":"y"}}]}}"#;
        let mut claude = Claude::default();
        assert_eq!(claude.read(calls).len(), 2);
        assert_eq!(
            claude.read(both),
            [
                step(StepKind::ToolResult {
                    call: Some(2),
                    ok: true,
                    size: 7
                }),
                step(StepKind::ToolResult {
                    call: Some(1),
                    ok: false,
                    size: 2
                }),
            ]
        );
        assert_eq!(claude.body(both, 0).as_deref(), Some("one\ntwo"));
        assert_eq!(claude.body(both, 1).as_deref(), Some("aa"));
        assert_eq!(claude.body(both, 2), None);
        assert_eq!(claude.body(RESULT, 0).as_deref(), Some("42"));
        assert_eq!(claude.body(CALL, 0), None);
    }

    #[test]
    fn save_and_restore_keep_open_calls() {
        let mut original = Claude::default();
        original.read(THINKING);
        original.read(CALL);
        let saved = original.save();
        assert!(saved.is_array());
        for state in [json!(saved.to_string()), saved] {
            let mut restored = Claude::default();
            restored.restore(&state);
            assert_eq!(
                restored.read(RESULT),
                [step(StepKind::ToolResult {
                    call: Some(2),
                    ok: true,
                    size: 2
                })]
            );
        }
        let mut fresh = Claude::default();
        fresh.restore(&json!(""));
        assert_eq!(fresh.save(), Claude::default().save());
    }

    // Captured: claude 2.1.336, 2026-12-04, haiku (usage and result trimmed): two model calls in turn one, then
    // the first of turn two.
    const USED_1A: &str = r#"{"type":"assistant","message":{"id":"msg_A","model":"claude-haiku-5-5","content":[{"type":"thinking","thinking":"Run it."}],"usage":{"input_tokens":2,"cache_creation_input_tokens":17798,"cache_read_input_tokens":12064,"output_tokens":2}},"parent_tool_use_id":null}"#;
    const USED_1B: &str = r#"{"type":"assistant","message":{"id":"msg_A","model":"claude-haiku-5-5","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":17798,"cache_read_input_tokens":12064,"output_tokens":2}},"parent_tool_use_id":null}"#;
    const USED_2: &str = r#"{"type":"assistant","message":{"id":"msg_B","model":"claude-haiku-5-5","content":[{"type":"text","text":"42"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":5450,"cache_read_input_tokens":29862,"output_tokens":2}},"parent_tool_use_id":null}"#;
    const DONE_1: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"42","usage":{"input_tokens":4,"cache_creation_input_tokens":23248,"cache_read_input_tokens":41926,"output_tokens":207},"modelUsage":{"claude-haiku-5-5":{"inputTokens":4,"outputTokens":207,"cacheReadInputTokens":41926,"cacheCreationInputTokens":23248,"contextWindow":1000000,"maxOutputTokens":128000}}}"#;
    const USED_3: &str = r#"{"type":"assistant","message":{"id":"msg_C","model":"claude-haiku-5-5","content":[{"type":"text","text":"PELICAN"}],"usage":{"input_tokens":2,"cache_creation_input_tokens":129,"cache_read_input_tokens":35312,"output_tokens":4}},"parent_tool_use_id":null}"#;

    fn context(used: u64) -> Event {
        Event::Context {
            used,
            window: 1_000_000,
        }
    }

    #[test]
    fn context_from_the_latest_call_once_the_window_is_known() {
        let mut claude = Claude::default();
        // No window before the first result: steps only.
        assert_eq!(claude.read(USED_1A).len(), 1);
        assert_eq!(claude.read(USED_1B).len(), 1);
        assert_eq!(claude.read(USED_2).len(), 1);
        assert_eq!(
            claude.read(DONE_1),
            [
                context(35_314),
                Event::TurnUsage(TurnUsage {
                    model: Some("claude-haiku-5-5".into()),
                    calls: Some(2),
                    input: Some(4),
                    cache_read: Some(41_926),
                    cache_write: Some(23_248),
                    output: Some(207),
                    context: Some(35_314),
                    ..TurnUsage::default()
                }),
                Event::Answered {
                    text: "42".into(),
                    error: None
                }
            ]
        );
        // Then each new call reports, after its steps; a repeat of the same usage does not.
        assert_eq!(
            claude.read(USED_3),
            [
                step(StepKind::Text {
                    text: "PELICAN".into()
                }),
                context(35_443)
            ]
        );
        assert_eq!(claude.read(USED_3).len(), 1);
        // The window survives a restart; the usage comes back with the next call.
        let mut restored = Claude::default();
        restored.restore(&claude.save());
        assert_eq!(restored.read(USED_2)[1], context(35_314));
        // The preceding version's three-element snapshot had no pending limit evidence.
        let mut from_three = Claude::default();
        from_three.restore(&json!([Steps::default(), 1000000, "claude-haiku-5-5"]));
        assert_eq!(from_three.read(USED_2)[1], context(35_314));
        assert!(matches!(
            &from_three.read(LIMIT_RESULT)[..],
            [Event::TurnUsage(_), Event::Answered { .. }]
        ));
        // So does a save from before context.
        let mut older = Claude::default();
        older.restore(&json!(r#"{"last":3,"calls":[["t9",2]]}"#));
        assert_eq!(
            older.read(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t9","content":"x"}]}}"#),
            [step(StepKind::ToolResult {
                call: Some(2),
                ok: true,
                size: 1
            })]
        );
    }

    #[test]
    fn a_subagent_call_is_not_the_agents_context() {
        let mut claude = Claude::default();
        claude.read(USED_2);
        claude.read(DONE_1);
        let sub = USED_3.replace(
            r#""parent_tool_use_id":null"#,
            r#""parent_tool_use_id":"toolu_x""#,
        );
        assert_eq!(claude.read(&sub).len(), 1);
    }
}
