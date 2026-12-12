//! Seats: an agent's lasting name, summary, soul, responsibilities, handover notes, skills and MCP servers, kept under
//! `<state>/seats/<name>/`. Only the shapes live here; `atmd` reads and writes them.

use crate::id::{AgentId, ValidId};
use crate::sandbox::SandboxConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Maximum bytes embedded directly from responsibilities.md or notes/handover.md in the startup brief.
pub const MAX_BRIEF_SECTION_BYTES: usize = 32 * 1024;

/// Maximum UTF-8 bytes in soul.md, kept well below Linux's per-argument limit.
pub const MAX_SOUL_BYTES: usize = 16 * 1024;

/// Maximum UTF-8 bytes read from `SKILL.md` when reading front-matter `description`.
pub const MAX_SKILL_HEADER_BYTES: usize = 16 * 1024;

/// Placeholder used when hiding secret parts of MCP URLs or settings from agent callers.
pub const HIDDEN: &str = "<hidden>";

/// Program file name of an MCP `command` entry: strips directory components (so host home paths
/// are never shown) and anything after whitespace (so inline arguments or tokens are never shown).
/// Validates the whole program token before taking the basename: returns `<hidden>` if the token
/// contains `=` or control characters, or empty string when no plain file name is present.
pub fn command_name(command: &str) -> String {
    let Some(program) = command.split_whitespace().next() else {
        return String::new();
    };
    if program.contains('=') || program.chars().any(char::is_control) {
        return HIDDEN.to_owned();
    }
    let Some(name) = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit('\\').next())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
    else {
        return String::new();
    };
    name.to_owned()
}

/// `scheme://host[:port]` of `url`, without path, query or fragment, which can hold secrets; the rest shows as
/// `/<hidden>`. Strict on purpose, so no parser can read a secret as the host: a URL with sign-in details (`@`),
/// a `\`, or anything but a plain `host[:port]` before the path is `<hidden>` whole.
pub fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return HIDDEN.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if url.contains(['@', '\\']) || !plain_chars(scheme, "+-.") || !host_port(authority) {
        return HIDDEN.to_owned();
    }
    if rest.len() > authority.len() {
        format!("{scheme}://{authority}/{HIDDEN}")
    } else {
        format!("{scheme}://{authority}")
    }
}

/// `host`, `host:port`, `[ipv6]` or `[ipv6]:port`, with a host of ASCII letters, digits, `.` and `-`.
fn host_port(authority: &str) -> bool {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => (host, Some(port)),
        _ => (authority, None),
    };
    let host_ok = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ipv6) => {
            plain_chars(ipv6, ":.")
                && ipv6
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || ":.".contains(c))
        }
        None => plain_chars(host, ".-"),
    };
    host_ok && port.is_none_or(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
}

/// Non-empty, and only ASCII letters, digits and `extra`.
fn plain_chars(text: &str, extra: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// Extracts the top-level `description` field from YAML front matter in `SKILL.md`.
/// Returns an empty string when there is no valid front matter or no `description`.
pub fn skill_description(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return String::new();
    }
    let mut front_matter = Vec::new();
    let mut closed = false;
    for line in lines {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        front_matter.push(line);
    }
    if !closed {
        return String::new();
    }
    let mut iter = front_matter.into_iter();
    while let Some(line) = iter.next() {
        let Some(rest) = line.strip_prefix("description:") else {
            continue;
        };
        let value = rest.trim();
        let raw = if is_block_scalar(value) || value.is_empty() {
            collect_indented(iter, None)
        } else if let Some(unquoted) = parse_yaml_quoted(value) {
            unquoted
        } else {
            collect_indented(iter, Some(value))
        };
        return raw.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    String::new()
}

fn is_block_scalar(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('|').or_else(|| value.strip_prefix('>')) else {
        return false;
    };
    rest.bytes().all(|b| matches!(b, b'-' | b'+' | b'1'..=b'9'))
}

fn collect_indented<'a>(lines: impl Iterator<Item = &'a str>, first: Option<&'a str>) -> String {
    let mut parts: Vec<&str> = first.into_iter().collect();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with([' ', '\t']) {
            break;
        }
        parts.push(line.trim());
    }
    parts.join(" ")
}

fn parse_yaml_quoted(value: &str) -> Option<String> {
    if let Some(inner) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.replace("''", "'"));
    }
    let inner = value.strip_prefix('"').and_then(|s| s.strip_suffix('"'))?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'r' | 't') => out.push(' '),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Some(out)
}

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

    #[test]
    fn url_origin_keeps_only_a_plain_scheme_and_host() {
        for (url, shown) in [
            ("https://example.invalid", "https://example.invalid"),
            (
                "https://example.invalid/mcp?token=SECRET",
                "https://example.invalid/<hidden>",
            ),
            (
                "http://example.invalid:8080#SECRET",
                "http://example.invalid:8080/<hidden>",
            ),
            ("http://[::1]:8080/mcp", "http://[::1]:8080/<hidden>"),
            ("https://user:SECRET@example.invalid/mcp", "<hidden>"),
            ("https://user:SECRET#@example.invalid", "<hidden>"),
            ("https://user:SECRET?@example.invalid", "<hidden>"),
            ("https://example.invalid\\SECRET", "<hidden>"),
            ("https://user:1234", "https://user:1234"),
            ("https://example.invalid:SECRET", "<hidden>"),
            ("https://a:1:2", "<hidden>"),
            ("https://[SECRET]", "<hidden>"),
            ("https://", "<hidden>"),
            ("SECRET", "<hidden>"),
        ] {
            assert_eq!(url_origin(url), shown, "{url}");
        }
    }

    #[test]
    fn skill_description_parses_yaml_front_matter() {
        assert_eq!(
            skill_description("---\nname: review\ndescription: Review PRs\n---\n# Body\n"),
            "Review PRs"
        );
        assert_eq!(
            skill_description("\u{feff}---\r\ndescription: 'Don''t skip tests'\r\n---\r\n"),
            "Don't skip tests"
        );
        assert_eq!(
            skill_description("---\ndescription: \"Check \\\"quoted\\\"\\nlines\"\n---\n"),
            "Check \"quoted\" lines"
        );
        assert_eq!(
            skill_description(
                "---\nname: x\ndescription: >-\n  First line\n  second line.\nauthor: Ada\n---\n"
            ),
            "First line second line."
        );
        assert_eq!(
            skill_description("---\ndescription: Line one\n  line two\nnext: val\n---\n"),
            "Line one line two"
        );
        assert_eq!(
            skill_description("---\nmetadata:\n  description: nested\n---\n"),
            ""
        );
        assert_eq!(
            skill_description("# No front matter\ndescription: body\n"),
            ""
        );
        assert_eq!(skill_description("---\ndescription: unclosed\n"), "");
        assert_eq!(skill_description("---\ndescription:\nother: x\n---\n"), "");
    }

    #[test]
    fn command_name_keeps_only_program_file_name() {
        for (command, shown) in [
            ("/usr/local/bin/demo-indexer", "demo-indexer"),
            ("/home/alice/.local/bin/my-mcp", "my-mcp"),
            ("npx", "npx"),
            ("./local-tool", "local-tool"),
            ("/usr/bin/demo-mcp --token=SECRET", "demo-mcp"),
            ("API_KEY=SECRET /usr/bin/demo-mcp", "<hidden>"),
            ("TOKEN=abc/def", "<hidden>"),
            ("TOKEN=abc/def /usr/bin/demo-mcp", "<hidden>"),
            (r"TOKEN=abc\def /usr/bin/demo-mcp", "<hidden>"),
            ("/dir\x07/bin/demo-mcp", "<hidden>"),
            (r"C:\Users\alice\bin\tool.exe", "tool.exe"),
            ("", ""),
            ("   ", ""),
            ("/", ""),
            ("..", ""),
        ] {
            assert_eq!(command_name(command), shown, "{command}");
        }
    }
}
