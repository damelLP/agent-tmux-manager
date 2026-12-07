//! Claude Code's headless `/usage` data, without a prompt or a model turn.

use super::{
    probe::{Probe, TIMEOUT},
    Snapshot, Window,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, process::Command};

const REQUEST_ID: &str = "u1";

pub(super) fn read(login: &Path, cwd: &Path) -> Snapshot {
    let mut command = Command::new("claude");
    command
        .current_dir(cwd)
        .env("CLAUDE_CONFIG_DIR", login)
        .env("DISABLE_AUTOUPDATER", "1")
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
            "--model",
            "haiku",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
        ]);
    // Do not let a service credential or a different OAuth login in atmd's environment shadow the folder.
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDECODE",
    ] {
        command.env_remove(name);
    }
    let mut probe = Probe::start(command, TIMEOUT).map_err(|e| e.to_string())?;
    probe.send(&json!({"type":"control_request", "request_id":REQUEST_ID,
        "request":{"subtype":"get_usage", "skip_behaviors":true}}))?;
    probe.close_input();
    let answer = probe.wait_for(|v| {
        v["type"] == "control_response"
            && v.get("response")
                .and_then(|response| response.get("request_id"))
                .and_then(Value::as_str)
                == Some(REQUEST_ID)
    })?;
    decode(answer.get("response").unwrap_or(&Value::Null))
}

#[derive(Deserialize)]
struct Limit {
    kind: String,
    group: Option<String>,
    percent: f64,
    percent_precise: Option<f64>,
    resets_at: Option<String>,
    is_active: bool,
    scope: Option<Scope>,
}

#[derive(Deserialize)]
struct Scope {
    model: Option<Model>,
}

#[derive(Deserialize)]
struct Model {
    display_name: Option<String>,
}

fn decode(answer: &Value) -> Snapshot {
    if answer["subtype"] != "success" {
        return Err("Claude refused the get_usage request".into());
    }
    let usage = &answer["response"];
    let rates = &usage["rate_limits"];
    if usage["rate_limits_available"] == false || rates["rate_limits_available"] == false {
        return Err(
            "subscription usage unavailable (no plan limits or missing profile access)".into(),
        );
    }
    let limits: Vec<Limit> = serde_json::from_value(rates["limits"].clone())
        .map_err(|_| "unexpected Claude usage response")?;
    if limits.is_empty() {
        return Err("Claude reported no usage windows".into());
    }
    limits
        .into_iter()
        .map(|limit| {
            let resets_at = limit
                .resets_at
                .as_deref()
                .map(str::parse::<jiff::Timestamp>)
                .transpose()
                .map_err(|_| "invalid Claude reset time")?
                .map(|t| t.as_second());
            Ok(Window {
                name: label(&limit),
                used_percent: limit.percent_precise.unwrap_or(limit.percent),
                resets_at,
                binding: limit.is_active,
            })
        })
        .collect()
}

fn label(limit: &Limit) -> String {
    let kind = limit.kind.as_str();
    if matches!(limit.group.as_deref(), Some("session" | "five_hour")) || kind.contains("five_hour")
    {
        return "5h".into();
    }
    if kind == "weekly_all" {
        return "7d all".into();
    }
    if kind == "weekly_scoped" {
        let name = limit
            .scope
            .as_ref()
            .and_then(|s| s.model.as_ref())
            .and_then(|m| m.display_name.as_deref());
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            return format!("7d {name}").chars().take(64).collect();
        }
    }
    kind.chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured: Claude Code 2.1.337, 2026-12-06. Only the envelope and usage fields we read are retained.
    #[test]
    fn decodes_claude_code_2_1_337_windows_and_binding_limit() {
        let reply = serde_json::from_str::<Value>(include_str!(
            "../../../tests/fixtures/claude-usage.json"
        ))
        .unwrap();
        let windows = decode(&reply["response"]).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (
                &*windows[0].name,
                windows[0].used_percent,
                windows[0].binding
            ),
            ("7d all", 36.8, false)
        );
        assert_eq!(
            (
                &*windows[1].name,
                windows[1].used_percent,
                windows[1].binding
            ),
            ("7d Fable", 63.1, true)
        );
        assert_eq!(windows[0].resets_at, Some(1797004799));
    }

    #[test]
    fn session_can_be_recognized_without_knowing_its_exact_kind() {
        for (kind, group, expected) in [
            ("unknown_session_kind", "session", "5h"),
            ("five_hour_scoped", "unknown", "5h"),
            ("weekly_scoped", "weekly", "weekly_scoped"),
        ] {
            let limit: Limit = serde_json::from_value(json!({
                "kind":kind, "group":group, "percent":1, "is_active":false
            }))
            .unwrap();
            assert_eq!(label(&limit), expected);
        }
    }

    #[test]
    fn non_subscription_and_control_error_do_not_yield_rows_or_raw_errors() {
        let reply = json!({"subtype":"success", "response":{"rate_limits_available":false}});
        assert!(decode(&reply)
            .unwrap_err()
            .starts_with("subscription usage unavailable"));
        let reply = json!({"subtype":"error", "error":"private details"});
        assert_eq!(
            decode(&reply).unwrap_err(),
            "Claude refused the get_usage request"
        );
    }
}
