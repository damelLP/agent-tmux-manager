//! What the registry keeps about one agent, and which ids it accepts.

use crate::id::{AgentId, SeatName};
use std::path::PathBuf;

use crate::sandbox::{EffectiveGrants, SandboxConfig};
use serde::{Deserialize, Serialize};

use crate::procid::ProcId;

/// What the registry knows about one running agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: AgentId,
    pub harness: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub dir: PathBuf,
    pub wrapper: Vec<String>,
    pub args: Vec<String>,
    pub launcher: ProcId,
    pub agent: ProcId,
    pub input: PathBuf,
    pub output: PathBuf,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// Whether this generation started directly, independent of any later daemon config change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unboxed: bool,
    #[serde(default)]
    pub grants: EffectiveGrants,
    /// The seat this agent sits in; `None` for a throwaway.
    #[serde(default)]
    pub seat: Option<SeatName>,
    /// Who started this run. Only legacy records have no start provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<Starter>,
    /// The skill names the agent was started with.
    #[serde(default)]
    pub skills: Vec<String>,
    /// The MCP server names the agent was started with.
    #[serde(default)]
    pub mcps: Vec<String>,
}

/// The authority under which the run was started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Starter {
    /// A person, or the daemon acting without an agent's grants (e.g. a scheduled wake).
    Person,
    Agent {
        id: AgentId,
        /// The starter's seat at the time. It need not still be running.
        seat: Option<SeatName>,
    },
}

/// `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`.
pub fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    id.len() <= 64 && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        for id in ["reviewer", "claude-1", "a.b_c", "A", &"a".repeat(64)] {
            assert!(valid_id(id), "{id:?} should be valid");
        }
        for id in ["", ".x", "-x", "a/b", "a b", &"a".repeat(65)] {
            assert!(!valid_id(id), "{id:?} should be invalid");
        }
    }

    #[test]
    fn old_record_without_sandbox_fields_loads_with_defaults() {
        let old = r#"{
            "id": "reviewer",
            "harness": "claude",
            "model": null,
            "dir": "/work",
            "wrapper": [],
            "args": [],
            "launcher": {"pid": 10, "start": 100},
            "agent": {"pid": 11, "start": 101},
            "input": "/r/agents/reviewer/in",
            "output": "/r/agents/reviewer/out"
        }"#;
        let rec: Record = serde_json::from_str(old).unwrap();
        assert!(!rec.manage);
        assert_eq!(rec.effort, None);
        assert_eq!(rec.sandbox, SandboxConfig::default());
        assert_eq!(rec.grants, EffectiveGrants::default());
        assert_eq!(rec.seat, None);
        assert_eq!(rec.started_by, None);
        assert!(rec.skills.is_empty() && rec.mcps.is_empty());
    }
}
