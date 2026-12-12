//! Freehand: the long-lived `freehand acp` command line and its Agent Client Protocol (ACP) dialect.
//!
//! Freehand speaks ACP v1 as newline-delimited JSON-RPC on stdin and stdout. A session is opened first
//! (`initialize`, `session/new`); each message is one `session/prompt` request whose response ends the turn, with
//! the agent's text arriving before it in `session/update` notifications.

use std::collections::VecDeque;
use std::path::Path;

use atm_core::harness::{
    self, AckMode, Dialect, Event, InterruptDialect, QueueTrack, SessionDialect,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The model a Freehand agent runs on when none is given. The owner's choice of 12 Dec 2026, "for now": without it
/// Freehand would use whatever its own settings name.
/// Seen: freehand 0.1.5 with a login, 2026-12-12, `--model gpt-6.2-astra` before `acp` starts and answers.
pub const DEFAULT_MODEL: &str = "gpt-6.2-astra";

/// The long-lived headless command line: program first, `acp` last.
pub fn argv(model: Option<&str>, effort: Option<&str>, extra: &[String]) -> Vec<String> {
    // Captured: freehand 0.1.5, 2026-12-11. `freehand acp` stays up before any input and between turns, and ends
    // when its stdin closes.
    // From freehand 0.1.5's docs/acp.md and `cmd_acp`: per-process overrides go before `acp` and apply to the
    // sessions it opens (`--model` seen with a login, `--effort` not yet); `--effort` takes none, low, medium, high,
    // xhigh or max. The caller's own options come after ours, so a `--model` among them wins over the default.
    let model_args = [
        "--model".to_owned(),
        model.unwrap_or(DEFAULT_MODEL).to_owned(),
    ];
    let effort_args = effort.map(|e| ["--effort".into(), e.into()]);
    std::iter::once("freehand".to_owned())
        .chain(model_args)
        .chain(effort_args.into_iter().flatten())
        .chain(extra.iter().cloned())
        .chain(["acp".to_owned()])
        .collect()
}

/// The request ids of the two opening lines.
const INITIALIZE: &str = "atm-init";
const NEW_SESSION: &str = "atm-session";
/// Before an interrupt's marker in its request id: the response names no method, so the id says what it answers.
const CANCEL: &str = "cancel:";
/// JSON-RPC's internal error. Freehand answers a prompt with it when the turn it ran failed; every other error code
/// refuses the prompt before anything was recorded.
const INTERNAL_ERROR: i64 = -32603;
/// The one internal error that is no failed turn. From freehand 0.1.5's `Server.receive` (acp.py), not seen in a
/// run: its answer when handling a request threw something unforeseen, which for a prompt is nearly always before
/// its turn was started. Its text is all that tells it from a failed turn, so any other text is taken for one.
/// Not quite always: `Controller.send` marks the session busy and records the message before it starts the turn's
/// thread, so if that last step throws (the record, or the thread's start), the message is in the session and the
/// answer is still this one. Trying again then puts the message in twice. That is rare and costs a repeated
/// message; taking every such answer for a failed turn would lose the message each time, so it is tried again.
const NOT_STARTED: &str = "Freehand could not complete the request.";

/// What Freehand's ACP lines mean to atmd. Saved whole.
#[derive(Default, Serialize, Deserialize)]
pub struct Freehand {
    /// The session `session/new` returned: every prompt names it.
    session: Option<String>,
    /// Why Freehand opened no session. Kept so that a message is refused with the reason, not left waiting.
    failed: Option<String>,
    /// Prompts written whose turn has not begun, oldest first.
    sent: VecDeque<String>,
    /// The prompt whose turn runs.
    open: Option<String>,
    /// The agent's message text since the open turn's last tool call: its answer, if the turn ends here.
    text: String,
}

impl Dialect for Freehand {
    // Captured: freehand 0.1.5, 2026-12-11. No receipt: a prompt's only response is its turn's end. The request id
    // comes back as given, so the marker is the id.
    fn ack_mode(&mut self) -> AckMode<'_> {
        AckMode::Queue(self)
    }

    fn line(&self, marker: &str, text: &str, _busy: bool) -> String {
        // With no session (Freehand refused to open one) the empty id makes Freehand refuse the prompt too
        // (captured: -32602 "sessionId must be a nonempty string."), and `read` gives the real reason.
        let session = self.session.as_deref().unwrap_or_default();
        format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": marker,
                "method": "session/prompt",
                "params": {"sessionId": session, "prompt": [{"type": "text", "text": text}]},
            })
        )
    }

    fn read(&mut self, line: &str) -> Vec<Event> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        match value.get("method").and_then(Value::as_str) {
            Some("session/update") => self.update(value.get("params").unwrap_or(&Value::Null)),
            Some(_) => Vec::new(),
            None => self.response(&value),
        }
    }

    fn save(&self) -> Value {
        json!(self)
    }

    fn restore(&mut self, saved: &Value) {
        if let Ok(state) = Freehand::deserialize(harness::snapshot(saved).as_ref()) {
            *self = state;
        }
    }

    fn interrupter(&self) -> Option<&dyn InterruptDialect> {
        Some(self)
    }

    fn session(&self) -> Option<&dyn SessionDialect> {
        Some(self)
    }

    // From freehand 0.1.5's docs/acp.md and `Conversation.prompt`, not yet run with a login: "A second prompt in an
    // already-busy session is rejected, not silently turned into a steering message."
    fn mid_turn(&self) -> bool {
        false
    }
}

impl SessionDialect for Freehand {
    fn open(&self, dir: &Path) -> String {
        // Captured: freehand 0.1.5, 2026-12-11. Both lines can be written at once: Freehand answers them in order.
        // `mcpServers` must be a list, and `cwd` an existing absolute folder.
        format!(
            "{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": INITIALIZE,
                "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": {}},
            }),
            json!({
                "jsonrpc": "2.0",
                "id": NEW_SESSION,
                "method": "session/new",
                "params": {"cwd": dir.to_string_lossy(), "mcpServers": []},
            })
        )
    }

    fn opened(&self) -> bool {
        self.session.is_some() || self.failed.is_some()
    }
}

impl QueueTrack for Freehand {
    fn enqueued(&mut self, marker: &str) {
        // A replay after a restart is the same prompt: Freehand refuses a second request under an id still
        // outstanding (freehand 0.1.5 `Server.receive`, from source), so it stays one turn.
        if !self.sent.iter().any(|sent| sent == marker) {
            self.sent.push_back(marker.to_owned());
        }
    }

    fn dropped(&mut self, marker: &str) {
        self.sent.retain(|sent| sent != marker);
    }
}

impl InterruptDialect for Freehand {
    fn interrupt(&self, marker: &str) -> String {
        // Captured: freehand 0.1.5, 2026-12-11. ACP makes `session/cancel` a notification, which Freehand does not
        // answer. Sent with an id it is answered `{"result":{}}` once the cancel is under way; idle, it answers the
        // same and does nothing.
        // From freehand 0.1.5's `Conversation.cancel` and docs/acp.md, not yet run with a login: the running model
        // request and command stop, and the prompt "resolves as `cancelled` after turn cleanup. A later prompt can
        // continue the session."
        let session = self.session.as_deref().unwrap_or_default();
        format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": format!("{CANCEL}{marker}"),
                "method": "session/cancel",
                "params": {"sessionId": session},
            })
        )
    }
}

impl Freehand {
    /// The turn's first output: the oldest prompt written is the one Freehand took.
    fn begin(&mut self) -> Vec<Event> {
        if self.open.is_some() {
            return Vec::new();
        }
        let Some(marker) = self.sent.pop_front() else {
            return Vec::new();
        };
        self.open = Some(marker.clone());
        self.text.clear();
        vec![Event::Taken { marker }]
    }

    // From freehand 0.1.5's `Conversation` (acp.py), not yet run with a login: a turn's output is `session/update`
    // notifications whose `update.sessionUpdate` is `agent_message_chunk` or `agent_thought_chunk` (`content.text`,
    // a delta), `tool_call` (a tool starts) or `tool_call_update` (its output so far, then its end).
    fn update(&mut self, params: &Value) -> Vec<Event> {
        // One session per run. Output of another (opened before atmd lost its state) is not this conversation's.
        if self.session.as_deref() != params["sessionId"].as_str() {
            return Vec::new();
        }
        let update = &params["update"];
        let Some(kind) = update["sessionUpdate"].as_str() else {
            return Vec::new();
        };
        let events = self.begin();
        if self.open.is_some() {
            match kind {
                "agent_message_chunk" => {
                    let delta = update.pointer("/content/text").and_then(Value::as_str);
                    self.text.push_str(delta.unwrap_or_default());
                }
                // What the agent said before a tool call is not its answer.
                "tool_call" => self.text.clear(),
                _ => {}
            }
        }
        events
    }

    fn response(&mut self, value: &Value) -> Vec<Event> {
        // Parse errors and a refused duplicate carry no id (captured: `"id": null`): nothing waits on them.
        let Some(id) = value["id"].as_str() else {
            return Vec::new();
        };
        let error = value.get("error").map(|error| {
            error["message"]
                .as_str()
                .unwrap_or("freehand gave no reason")
                .to_owned()
        });
        if let Some(marker) = id.strip_prefix(CANCEL) {
            return vec![Event::Interrupt {
                marker: marker.to_owned(),
                error,
            }];
        }
        match id {
            // Captured: freehand 0.1.5, 2026-12-11. A second `initialize` (an opening written again after a
            // restart) is refused "Already initialized." and changes nothing; the session it comes with opens.
            INITIALIZE => Vec::new(),
            NEW_SESSION => {
                // The first session opened is the conversation: a later one (the opening written again) is left
                // unused.
                if self.session.is_none() {
                    match value.pointer("/result/sessionId").and_then(Value::as_str) {
                        Some(session) => {
                            self.session = Some(session.to_owned());
                            self.failed = None;
                        }
                        None => {
                            self.failed =
                                Some(error.unwrap_or_else(|| "it named no session".to_owned()));
                        }
                    }
                }
                Vec::new()
            }
            marker => self.prompt_ended(marker, value, error),
        }
    }

    /// The response to the prompt `marker`: its turn's end, or its refusal.
    fn prompt_ended(&mut self, marker: &str, value: &Value, error: Option<String>) -> Vec<Event> {
        let running = self.open.as_deref() == Some(marker);
        let waiting = self.sent.iter().any(|sent| sent == marker);
        if !running && !waiting {
            return Vec::new();
        }
        let code = value.pointer("/error/code").and_then(Value::as_i64);
        let failed = code == Some(INTERNAL_ERROR) && error.as_deref() != Some(NOT_STARTED);
        if let (Some(why), false) = (&error, running || failed) {
            // Captured: freehand 0.1.5, 2026-12-11: -32000 "Authentication required. Run `freehand login` in a
            // terminal first." and -32602 for a bad request, both at once and with nothing recorded. Its source
            // says the same of every -32000 ("nothing was recorded, so the client may resend"). A refusal is tried
            // again; a failed turn is not, since its message is in the session and a second try would add it twice,
            // and would be no use against a usage limit, which the same error covers.
            self.sent.retain(|sent| sent != marker);
            let why = match &self.failed {
                Some(failed) => format!("freehand opened no session: {failed}"),
                None => why.clone(),
            };
            return vec![Event::Refused {
                marker: marker.to_owned(),
                why,
            }];
        }
        let mut events = Vec::new();
        if !running {
            // The turn ended with no output before its response.
            self.sent.retain(|sent| sent != marker);
            self.text.clear();
            events.push(Event::Taken {
                marker: marker.to_owned(),
            });
        }
        self.open = None;
        // From freehand 0.1.5's `Conversation.prompt` (acp.py), not yet run with a login: `stopReason` is
        // `end_turn`, `cancelled` (after `session/cancel`), `refusal`, `max_turn_requests` or `max_tokens`; a turn
        // that failed is the error -32603 "The Freehand turn failed or reached a usage limit.", which does not tell
        // a subscription limit from any other failure.
        let reason = value.pointer("/result/stopReason").and_then(Value::as_str);
        let error = error.or_else(|| match reason {
            Some("end_turn") => None,
            Some("cancelled") => Some(harness::ABORTED.to_owned()),
            Some(reason) => Some(reason.to_owned()),
            None => Some("freehand gave no stop reason".to_owned()),
        });
        events.push(Event::Answered {
            text: std::mem::take(&mut self.text),
            error,
        });
        events
    }
}

#[cfg(test)]
mod tests;
