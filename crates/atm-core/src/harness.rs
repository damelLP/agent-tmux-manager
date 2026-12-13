//! The harnesses atm can start, and the dialect atmd speaks to one it messages. Each one's command line and
//! dialect live in its adapter crate.

use crate::step::StepKind;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A known harness. Stored IDs remain valid even when its adapter isn't built in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Pi,
    Codex,
    Agy,
    Freehand,
}

/// A harness name atm does not know.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{0}")]
pub struct HarnessError(pub String);

impl Harness {
    /// Parse a harness name: `claude`, `pi`, `codex`, `agy` or `freehand`. No aliases.
    pub fn parse(name: &str) -> Result<Harness, HarnessError> {
        match name {
            "claude" => Ok(Harness::Claude),
            "pi" => Ok(Harness::Pi),
            "codex" => Ok(Harness::Codex),
            "agy" => Ok(Harness::Agy),
            "freehand" => Ok(Harness::Freehand),
            _ => Err(HarnessError(format!(
                "unknown harness '{name}' (known: claude, pi, codex, agy, freehand)"
            ))),
        }
    }

    /// The harness's name, as `parse` takes it.
    pub fn id(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Pi => "pi",
            Harness::Codex => "codex",
            Harness::Agy => "agy",
            Harness::Freehand => "freehand",
        }
    }
}

/// The error of a turn the harness ended because it was asked to: an interrupt, not a failure. Only that ends a turn
/// as the interrupter's; any other error is the turn's own.
pub const ABORTED: &str = "aborted";
/// How a confirmed subscription limit is reported when the failed turn is not retried.
pub const USAGE_LIMIT: &str = "subscription usage limit reached";

/// The scope of a confirmed subscription limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageScope {
    #[default]
    Login,
    /// A model-specific window. If the harness did not name a model, the caller can use the
    /// seat's configured model. Lack of a name never makes this a login-wide limit.
    Model(Option<String>),
    /// Mark the whole login unless subscription usage confirms a full window for the run's model.
    LoginUnlessModelFull,
}

/// Counters for one ATM turn, not cumulative session statistics. Absent counters were not reported.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Main agent's model calls, excluding subagents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    /// Fresh input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    /// Subagent tokens of all kinds accounted for in the same interval as `cost`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_tokens: Option<u64>,
    /// Context tokens at the end, not the sum across model calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// The harness's dollar estimate, not a bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// What one line of a harness's output says about the lines written to it.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The harness has the line.
    Received { marker: String },
    /// The line is now part of the conversation.
    Taken { marker: String },
    /// The model finished with no tool calls left.
    Answered { text: String, error: Option<String> },
    /// The turn ended at a confirmed subscription limit, not a temporary throttle. The reset,
    /// when known, is Unix epoch milliseconds. This replaces `Answered` for the turn.
    UsageLimit {
        scope: UsageScope,
        reset_at_ms: Option<u64>,
    },
    /// The harness rejected the line.
    Refused { marker: String, why: String },
    /// The harness dropped a line it had not taken, because an interrupt asked it to: the message waits again.
    Withdrawn { marker: String },
    /// An interrupt asked the harness to drop a line it had not taken, and it kept it: it runs next.
    Kept { marker: String },
    /// The harness answered the interrupt line `marker`: it is ending whatever turn it runs (`None`; with none
    /// running it does nothing), or it would not, and why.
    Interrupt {
        marker: String,
        error: Option<String>,
    },
    /// One step of the turn. Steps are numbered from 1 in the order a dialect yields them over one run's
    /// output, read from its start; a `ToolResult`'s `call` is that number.
    Step(StepKind),
    /// How full the agent's context is: the tokens its latest model call was sent, and the window's size. Only
    /// where the harness reports both.
    Context { used: u64, window: u64 },
    /// Once per turn, on the same output line and before the event that ends it.
    TurnUsage(TurnUsage),
    /// The harness began a new conversation in the same process (claude's `/clear`): what the agent was shown,
    /// the intro among it, is gone.
    Reset,
    /// A setting changed for the rest of the run (claude's `/model`).
    Setting(Setting),
}

/// Which of a person's slash commands a harness runs when given the bare text as a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commands {
    /// None yet: each is refused, and never reaches the harness.
    None,
    /// Every one: the harness decides what it means.
    All,
    /// Only these, each matched as the whole line.
    Only(&'static [&'static str]),
}

impl Commands {
    /// Whether this harness runs `command` (such as `"/model"` or `"/effort"`).
    pub fn allows(self, command: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Only(these) => these.contains(&command),
        }
    }
}

/// What kind of option a harness adapter offers for `seat.choices`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessChoiceKind {
    Skill,
    Mcp,
    Model,
    Effort,
}

/// One choice reported by a harness adapter (always `source = harness` on the wire).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessChoice {
    pub kind: HarnessChoiceKind,
    pub name: String,
    pub description: String,
}

/// A setting a slash command changed for the rest of the run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setting {
    Model(String),
    Effort(String),
}

/// Some harnesses echo an exact marker. Others need the queued markers to correlate output.
pub enum AckMode<'a> {
    Receipts,
    Queue(&'a mut dyn QueueTrack),
}

pub trait QueueTrack {
    fn enqueued(&mut self, marker: &str);
    fn dropped(&mut self, marker: &str);
}

/// Whether a write interrupted by a crash can be replayed. Pi echoes receipts but
/// also tracks a queue for output that arrives before the receipt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WritePolicy {
    Replay,
    HoldUncertain,
}

pub trait InterruptDialect {
    /// Lines to end a turn while keeping the harness alive, correlated by marker.
    fn interrupt(&self, marker: &str) -> String;
}

pub trait ToolBodyDialect {
    /// Body of result number `nth` on the original output line.
    fn body(&self, line: &str, nth: usize) -> Option<String>;
}

pub trait TurnStatsDialect {
    fn settled(&self) -> bool;
    /// Question to send after a turn ends and the harness settles.
    fn after_turn(&self) -> String;
}

/// A harness whose session is opened by lines of its own before any message, and whose messages need what it answers
/// (a session id, say).
pub trait SessionDialect {
    /// The lines that open a session working in `dir`. Written once; after a restart that cannot tell whether they
    /// went out they are written a second time, so the harness may get them twice and answer twice.
    fn open(&self, dir: &Path) -> String;
    /// The harness has answered them: [`Dialect::line`] can make a message's line.
    fn opened(&self) -> bool;
}

pub trait Dialect: Send {
    fn ack_mode(&mut self) -> AckMode<'_>;
    fn line(&self, marker: &str, text: &str, busy: bool) -> String;
    fn read(&mut self, line: &str) -> Vec<Event>;
    fn save(&self) -> serde_json::Value;
    fn restore(&mut self, saved: &serde_json::Value);
    /// Reading starts after existing output, with no checkpoint to supply a baseline.
    fn joined_mid_run(&mut self) {}
    /// The state just restored was saved before this dialect yielded steps: the run's output up to there was
    /// read with none, so its steps are numbered from where reading goes on.
    fn restored_without_steps(&self) -> bool {
        false
    }
    fn write_policy(&self) -> WritePolicy {
        WritePolicy::Replay
    }
    fn interrupter(&self) -> Option<&dyn InterruptDialect> {
        None
    }
    fn tool_bodies(&self) -> Option<&dyn ToolBodyDialect> {
        None
    }
    fn turn_stats(&self) -> Option<&dyn TurnStatsDialect> {
        None
    }
    /// `None`: the harness takes messages from its first line on.
    fn session(&self) -> Option<&dyn SessionDialect> {
        None
    }
    /// Whether the harness takes a message while it runs a turn. `false`: it refuses one, so nothing is written
    /// into an open turn, and what would have been waits to start the next.
    fn mid_turn(&self) -> bool {
        true
    }
    /// The model the harness resolved for this run, if it reported one.
    fn current_model(&self) -> Option<&str> {
        None
    }
    fn commands(&self) -> Commands {
        Commands::None
    }
    /// The setting a person's slash command, answered with `reply`, changed, where only the reply tells.
    fn setting(&self, _command: &str, _reply: &str) -> Option<Setting> {
        None
    }
}

/// Older checkpoints wrapped the adapter's JSON in an additional JSON string.
pub fn snapshot(value: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    match value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
    {
        Some(inner) => std::borrow::Cow::Owned(inner),
        None => std::borrow::Cow::Borrowed(value),
    }
}

/// The first recognized display argument. Other fields may contain credentials.
pub fn tool_label(args: &serde_json::Value, keys: &[&str]) -> String {
    if let Some(cmd) = args["command"].as_str() {
        return command_label(cmd);
    }
    keys.iter()
        .find_map(|key| args[*key].as_str())
        .map(label)
        .unwrap_or_default()
}

/// The longest tool-call label, in characters.
pub const LABEL: usize = 60;

/// A tool call's label from its main argument: the first line, at most [`LABEL`] characters.
pub fn label(main: &str) -> String {
    let line = main.trim().lines().next().unwrap_or_default().trim_end();
    if line.chars().count() <= LABEL {
        return line.to_owned();
    }
    let mut short: String = line.chars().take(LABEL - 1).collect();
    short.push('…');
    short
}

/// A shell command's label: as [`label`], with a program named by its full path named by its file name, so that the
/// words after it fit (an agent runs atm by its full path).
pub fn command_label(command: &str) -> String {
    let line = command.trim_start();
    let (program, rest) = line.split_at(line.find(char::is_whitespace).unwrap_or(line.len()));
    match program.rsplit_once('/') {
        Some((_, name)) if program.starts_with('/') && !name.is_empty() => {
            label(&format!("{name}{rest}"))
        }
        _ => label(line),
    }
}

/// Numbers a dialect's steps as [`Event::Step`] says, and keeps each open tool call's number until its result.
/// Dialects save it with their state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Steps {
    last: u64,
    /// The harness's id for each tool call not yet answered, and the call's step number.
    calls: Vec<(String, u64)>,
}

impl Steps {
    /// A thinking or text step.
    pub fn step(&mut self, kind: StepKind) -> Event {
        self.last += 1;
        Event::Step(kind)
    }

    /// A tool call the harness names `id`.
    pub fn call(&mut self, id: &str, tool: String, label: String) -> Event {
        let event = self.step(StepKind::ToolCall { tool, label });
        self.calls.push((id.to_owned(), self.last));
        event
    }

    /// The result of the call named `id`; `call` is `None` when no open call has that id.
    pub fn result(&mut self, id: &str, ok: bool, size: u64) -> Event {
        let call = self
            .calls
            .iter()
            .position(|(open, _)| open == id)
            .map(|i| self.calls.remove(i).1);
        self.step(StepKind::ToolResult { call, ok, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        assert_eq!(Harness::parse("claude"), Ok(Harness::Claude));
        assert_eq!(Harness::parse("pi"), Ok(Harness::Pi));
        assert_eq!(Harness::parse("codex"), Ok(Harness::Codex));
        assert_eq!(Harness::parse("agy"), Ok(Harness::Agy));
        assert_eq!(Harness::parse("freehand"), Ok(Harness::Freehand));
        assert_eq!(
            Harness::parse("nope").unwrap_err().to_string(),
            "unknown harness 'nope' (known: claude, pi, codex, agy, freehand)"
        );
        for h in [
            Harness::Claude,
            Harness::Pi,
            Harness::Codex,
            Harness::Agy,
            Harness::Freehand,
        ] {
            assert_eq!(Harness::parse(h.id()), Ok(h));
        }
    }

    #[test]
    fn labels() {
        assert_eq!(label("  ls -la\nsecond line"), "ls -la");
        assert_eq!(label(""), "");
        let long = "é".repeat(LABEL + 5);
        let short = label(&long);
        assert_eq!(short.chars().count(), LABEL);
        assert!(short.ends_with('…'));
        assert_eq!(label(&"x".repeat(LABEL)), "x".repeat(LABEL));
    }

    #[test]
    fn command_labels() {
        assert_eq!(
            command_label("/home/x/target/debug/atm send a --blocker 'hi'"),
            "atm send a --blocker 'hi'"
        );
        assert_eq!(command_label("  /usr/bin/ls"), "ls");
        assert_eq!(command_label("ls /tmp/x"), "ls /tmp/x");
        assert_eq!(command_label("/tmp/"), "/tmp/");
        assert_eq!(command_label(""), "");
    }

    #[test]
    fn steps_number_calls_and_results() {
        let mut steps = Steps::default();
        let text = |t: &str| StepKind::Text { text: t.into() };
        assert_eq!(steps.step(text("a")), Event::Step(text("a")));
        steps.call("x", "Bash".into(), "ls".into());
        steps.call("y", "Read".into(), "a.rs".into());
        let result = |call, ok| Event::Step(StepKind::ToolResult { call, ok, size: 3 });
        assert_eq!(steps.result("y", true, 3), result(Some(3), true));
        assert_eq!(steps.result("y", true, 3), result(None, true));
        assert_eq!(steps.result("x", false, 3), result(Some(2), false));
        assert_eq!(steps.last, 6);
        assert!(steps.calls.is_empty());
    }

    #[test]
    fn commands_allows() {
        assert!(!Commands::None.allows("/model"));
        assert!(Commands::All.allows("/model"));
        assert!(Commands::All.allows("/effort"));
        assert!(Commands::Only(&["/compact"]).allows("/compact"));
        assert!(!Commands::Only(&["/compact"]).allows("/model"));
    }
}
