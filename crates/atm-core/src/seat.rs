//! Seats: an agent's lasting name, summary, soul, responsibilities, handover notes, skills and MCP servers, kept under
//! `<state>/seats/<name>/`. Only the shapes live here; `atmd` reads and writes them.

use crate::id::{AgentId, ValidId};
use crate::sandbox::SandboxConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Maximum bytes embedded directly from responsibilities.md or notes/handover.md in the startup brief.
pub const MAX_BRIEF_SECTION_BYTES: usize = 32 * 1024;

/// Maximum UTF-8 bytes in soul.md, kept well below Linux's per-argument limit.
pub const MAX_SOUL_BYTES: usize = 16 * 1024;

/// Voice names use the seat ID size and initial-character rules, but a narrower alphabet.
pub fn parse_voice(name: &str) -> Result<ValidId, &'static str> {
    const GRAMMAR: &str = "a voice name must be 1–64 characters, start with a lowercase ASCII letter or digit, and contain only lowercase ASCII letters, digits or hyphens";
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(GRAMMAR);
    }
    name.parse().map_err(|_| GRAMMAR)
}

/// Read an optional voice name using the same validation as `--voice`.
pub fn deserialize_voice<'de, D>(deserializer: D) -> Result<Option<ValidId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .as_deref()
        .map(|name| parse_voice(name).map_err(serde::de::Error::custom))
        .transpose()
}

/// On-disk `seats/<name>/seat.toml`. Unknown fields are refused so a typo such as `skils` fails loudly.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatConfig {
    #[serde(default)]
    pub summary: String,
    /// The agent this seat reports to, whether running or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<AgentId>,
    /// A custom heading for this seat's section in the agents list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// The voice channels can use for spoken replies.
    #[serde(
        default,
        deserialize_with = "deserialize_voice",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<ValidId>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Absolute or `~`-prefixed; `None` means the caller's folder.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub skills: Vec<ValidId>,
    #[serde(default)]
    pub mcps: Vec<ValidId>,
    #[serde(default)]
    pub manage: bool,
    #[serde(default)]
    pub sandbox: SandboxConfig,
}

/// On-disk `skills/defaults.toml`: the shared skills every seat gets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillDefaults {
    #[serde(default)]
    pub skills: Vec<ValidId>,
}

/// On-disk `mcps/<name>.json` (shared or seat-local), in the standard MCP JSON shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpServer {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// Where a seat's skill comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    /// `skills/defaults.toml`.
    Baseline,
    /// Named in `seat.toml` and found in `skills/`.
    Shared,
    /// In the seat's own `skills/`.
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSkill {
    pub name: ValidId,
    pub source: SkillSource,
    /// The folder holding `SKILL.md`.
    pub dir: PathBuf,
}

/// Where a seat's MCP server definition comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpSource {
    /// `mcps/<name>.json`.
    Shared,
    /// The seat's own `mcps/<name>.json`.
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedMcp {
    pub name: ValidId,
    pub source: McpSource,
    pub server: McpServer,
}

/// Public discovery view returned by `seat.show`. Deliberately omits private notes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatView {
    pub name: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unboxed: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<AgentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_voice",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice: Option<ValidId>,
    pub responsibilities: String,
    /// Byte size of a nonempty soul.md. Discovery never exposes the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_bytes: Option<u64>,
    pub harness: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub dir: Option<PathBuf>,
    pub manage: bool,
    pub sandbox: SandboxConfig,
    pub skills: Vec<ResolvedSkill>,
    pub mcps: Vec<ResolvedMcp>,
}

/// One row of `atm list` / `atm list --all`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListEntry {
    pub id: String,
    pub running: bool,
    pub seat: bool,
    pub summary: String,
}

/// Identity context embedded into a running seat's first-message intro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatBrief {
    pub name: String,
    /// Only for harnesses without a proven system prompt extension.
    pub fallback_soul: Option<String>,
    pub responsibilities: String,
    pub responsibilities_path: PathBuf,
    pub responsibilities_truncated: bool,
    pub notes_dir: PathBuf,
    pub handover_path: PathBuf,
    pub handover: String,
    pub handover_truncated: bool,
    /// Filenames in `notes/` other than `handover.md`, sorted.
    pub other_notes: Vec<String>,
    pub local_skills_dir: PathBuf,
    /// The seat's live schedules, one line each in plain words: filled by atmd, which holds them.
    pub schedules: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn voice_names_use_a_narrower_alphabet_than_seats() {
        assert_eq!(parse_voice("voice-2").unwrap(), "voice-2");
        assert!(parse_voice(&"a".repeat(64)).is_ok());
        assert!(parse_voice(&"a".repeat(65)).is_err());
        for bad in ["", "-voice", "Voice", "voice_2", "voice.2", "voix-é"] {
            assert!(parse_voice(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn seat_config_defaults() {
        let config: SeatConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, SeatConfig::default());
        assert_eq!(config.summary, "");
        assert!(config.harness.is_none() && config.model.is_none() && config.dir.is_none());
        assert_eq!(config.effort, None);
        assert_eq!(config.lead, None);
        assert_eq!(config.section, None);
        assert!(serde_json::to_value(&config)
            .unwrap()
            .get("section")
            .is_none());
        assert_eq!(config.voice, None);
        assert!(config.skills.is_empty() && config.mcps.is_empty());
        assert!(!config.manage);
        assert_eq!(config.sandbox, SandboxConfig::default());
    }

    #[test]
    fn seat_config_refuses_unknown_fields() {
        assert!(serde_json::from_str::<SeatConfig>(r#"{"skils": ["x"]}"#).is_err());
        assert!(serde_json::from_str::<SeatConfig>(r#"{"lead": "@ada"}"#).is_err());
        assert!(serde_json::from_str::<SeatConfig>(r#"{"sandbox": {"rww": []}}"#).is_err());
        assert!(serde_json::from_str::<SkillDefaults>(r#"{"skill": []}"#).is_err());
    }

    #[test]
    fn seat_config_round_trip() {
        let config = SeatConfig {
            summary: "Reviews pull requests".into(),
            lead: Some("chief".parse().unwrap()),
            section: Some("Code review".into()),
            voice: Some("voice-2".parse().unwrap()),
            harness: Some("claude".into()),
            model: Some("claude-haiku-5-5".into()),
            effort: Some("low".into()),
            dir: Some("~/git/x".into()),
            skills: vec!["review".parse().unwrap()],
            mcps: vec!["github".parse().unwrap()],
            manage: true,
            sandbox: SandboxConfig {
                offline: true,
                ..SandboxConfig::default()
            },
        };
        let text = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<SeatConfig>(&text).unwrap(), config);
    }

    #[test]
    fn mcp_server_stdio_round_trip() {
        let stdio: McpServer = serde_json::from_value(json!({
            "command": "npx",
            "args": ["-y", "server"],
            "env": {"K": "V"}
        }))
        .unwrap();
        assert_eq!(
            stdio,
            McpServer::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "server".into()],
                env: BTreeMap::from([("K".into(), "V".into())]),
            }
        );
        let back: McpServer =
            serde_json::from_value(serde_json::to_value(&stdio).unwrap()).unwrap();
        assert_eq!(back, stdio);

        let bare: McpServer = serde_json::from_value(json!({"command": "srv"})).unwrap();
        assert_eq!(
            bare,
            McpServer::Stdio {
                command: "srv".into(),
                args: vec![],
                env: BTreeMap::new(),
            }
        );
    }

    #[test]
    fn mcp_server_http_round_trip() {
        let http: McpServer = serde_json::from_value(json!({
            "url": "https://mcp.example/x",
            "headers": {"Authorization": "Bearer t"}
        }))
        .unwrap();
        assert_eq!(
            http,
            McpServer::Http {
                url: "https://mcp.example/x".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer t".into())]),
            }
        );
        let back: McpServer = serde_json::from_value(serde_json::to_value(&http).unwrap()).unwrap();
        assert_eq!(back, http);

        assert!(serde_json::from_value::<McpServer>(json!({"args": []})).is_err());
    }

    #[test]
    fn sources_are_snake_case() {
        assert_eq!(
            serde_json::to_value(SkillSource::Baseline).unwrap(),
            "baseline"
        );
        assert_eq!(serde_json::to_value(SkillSource::Shared).unwrap(), "shared");
        assert_eq!(serde_json::to_value(SkillSource::Local).unwrap(), "local");
        assert_eq!(serde_json::to_value(McpSource::Shared).unwrap(), "shared");
        assert_eq!(serde_json::to_value(McpSource::Local).unwrap(), "local");
    }

    #[test]
    fn seat_view_has_no_notes() {
        let view = SeatView {
            name: "reviewer".into(),
            running: false,
            unboxed: false,
            summary: "Reviews".into(),
            lead: None,
            section: None,
            voice: None,
            responsibilities: "Review every PR.".into(),
            soul_bytes: None,
            harness: None,
            model: None,
            effort: None,
            dir: None,
            manage: false,
            sandbox: SandboxConfig::default(),
            skills: vec![ResolvedSkill {
                name: "review".parse().unwrap(),
                source: SkillSource::Shared,
                dir: "/r/skills/review".into(),
            }],
            mcps: vec![],
        };
        let value = serde_json::to_value(&view).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            keys.iter()
                .all(|k| !k.contains("note") && !k.contains("handover")),
            "{keys:?}"
        );
        assert_eq!(serde_json::from_value::<SeatView>(value).unwrap(), view);
    }
}
