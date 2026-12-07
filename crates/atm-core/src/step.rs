//! One thing an agent does inside a turn, the same shape for every harness. The daemon never invents a step: what
//! a harness does not report is not shown.

use serde::{Deserialize, Serialize};

/// A step of a turn. It carries no time: the output file holds none, so a trace rebuilt from it could not have one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// The step's number in this run of the agent, from 1.
    pub n: u64,
    /// The turn it belongs to, from 1 in this run.
    pub turn: u64,
    #[serde(flatten)]
    pub kind: StepKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// A stretch of thinking, as the harness shows it.
    Thinking { text: String },
    /// A tool call: the tool's name and a short label for its main argument.
    ToolCall { tool: String, label: String },
    /// A tool's result. Its body is not in the stream: a client asks for it by the step's number.
    ToolResult {
        /// The `n` of the tool call it answers, where the harness says.
        call: Option<u64>,
        ok: bool,
        /// The body's size in bytes.
        size: u64,
    },
    /// Text the model wrote.
    Text { text: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn step_shapes() {
        let cases = [
            (
                StepKind::Thinking { text: "t".into() },
                json!({"n": 1, "turn": 2, "kind": "thinking", "text": "t"}),
            ),
            (
                StepKind::ToolCall {
                    tool: "Edit".into(),
                    label: "a.rs".into(),
                },
                json!({"n": 1, "turn": 2, "kind": "tool_call", "tool": "Edit", "label": "a.rs"}),
            ),
            (
                StepKind::ToolResult {
                    call: Some(7),
                    ok: true,
                    size: 2048,
                },
                json!({"n": 1, "turn": 2, "kind": "tool_result", "call": 7, "ok": true, "size": 2048}),
            ),
            (
                StepKind::Text { text: "x".into() },
                json!({"n": 1, "turn": 2, "kind": "text", "text": "x"}),
            ),
        ];
        for (kind, wire) in cases {
            let step = Step {
                n: 1,
                turn: 2,
                kind,
            };
            assert_eq!(serde_json::to_value(&step).unwrap(), wire);
            assert_eq!(serde_json::from_value::<Step>(wire).unwrap(), step);
        }
    }
}
