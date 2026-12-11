//! Claude Code's headless `/usage` data, without a prompt or a model turn.

use super::{probe::Probe, Snapshot};
use atm_claude_adapter::subscription::{self, Window};
use serde_json::{json, Value};
use std::{path::Path, process::Command, time::Instant};

const REQUEST_ID: &str = "u1";

pub(super) const PROGRAM: &str = "claude";

pub(super) fn read(
    program: &Path,
    login: &Path,
    cwd: &Path,
    deadline: Instant,
) -> Snapshot<Window> {
    let mut command = Command::new(program);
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
    let mut probe = Probe::before(command, deadline).map_err(|e| e.to_string())?;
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
    subscription::decode(answer.get("response").unwrap_or(&Value::Null))
}
