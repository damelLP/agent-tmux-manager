//! Codex's headless command line and app-server protocol.

pub mod usage;

use atm_core::seat::{McpServer, ResolvedMcp};

/// The long-lived headless command line: program first, `extra` last.
pub fn argv(model: Option<&str>, effort: Option<&str>, extra: &[String]) -> Vec<String> {
    // Captured: codex codex-cli 0.167.0, 2026-12-02. app-server (experimental) stays up on a
    // pipe; config/read reported the model given by -c. The value is TOML, so it is quoted.
    let base = ["codex", "app-server"];
    let model_args = model.map(|m| ["-c".into(), format!("model={}", quote(m))]);
    // Captured: codex-cli 0.174.0, 2026-12-05. `config/read` returned `high` when app-server took
    // `-c 'model_reasoning_effort="high"'`.
    let effort_args = effort.map(|e| ["-c".into(), format!("model_reasoning_effort={}", quote(e))]);
    base.iter()
        .map(|s| s.to_string())
        .chain(model_args.into_iter().flatten())
        .chain(effort_args.into_iter().flatten())
        .chain(extra.iter().cloned())
        .collect()
}

/// CLI flags for a seat's isolated codex session: disables apps/plugins and personal MCPs, and adds stdio MCPs.
pub fn seat_args(disabled_mcps: &[String], mcps: &[ResolvedMcp]) -> Result<Vec<String>, String> {
    // Captured: codex codex-cli 0.167.0, 2026-12-03. `--disable apps` drops account connectors
    // (`codex_apps`) and `--disable plugins` drops plugin skills. `-c mcp_servers.<name>...`
    // merges with `$CODEX_HOME/config.toml`, so personal servers there are disabled by name
    // (`enabled=false`) while keeping the owner's other settings. HTTP MCPs were not probed.
    let mut out = vec![
        "--disable".to_owned(),
        "apps".to_owned(),
        "--disable".to_owned(),
        "plugins".to_owned(),
    ];
    for name in disabled_mcps {
        let key = toml_key(name);
        out.push("-c".to_owned());
        out.push(format!("mcp_servers.{key}.enabled=false"));
    }
    for mcp in mcps {
        let key = toml_key(&mcp.name);
        match &mcp.server {
            McpServer::Stdio { command, args, env } => {
                out.push("-c".to_owned());
                out.push(format!("mcp_servers.{key}.command={}", quote(command)));
                let quoted_args: Vec<String> = args.iter().map(|a| quote(a)).collect();
                out.push("-c".to_owned());
                out.push(format!(
                    "mcp_servers.{key}.args=[{}]",
                    quoted_args.join(",")
                ));
                if !env.is_empty() {
                    let pairs: Vec<String> = env
                        .iter()
                        .map(|(k, v)| format!("{}={}", toml_key(k), quote(v)))
                        .collect();
                    out.push("-c".to_owned());
                    out.push(format!("mcp_servers.{key}.env={{{}}}", pairs.join(",")));
                }
            }
            McpServer::Http { .. } => {
                return Err(format!(
                    "harness 'codex' does not support HTTP seat MCPs yet (MCP '{}')",
                    mcp.name
                ));
            }
        }
    }
    Ok(out)
}

fn toml_key(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        s.to_owned()
    } else {
        quote(s)
    }
}

/// A string as a quoted literal; a JSON string is also a valid TOML basic string.
fn quote(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_codex() {
        assert_eq!(argv(None, None, &[]), ["codex", "app-server"]);
        assert_eq!(
            argv(Some("m1"), Some("high"), &["--x".to_string()]),
            [
                "codex",
                "app-server",
                "-c",
                "model=\"m1\"",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--x"
            ]
        );
    }

    #[test]
    fn seat_args_disables_apps_plugins_and_personal_mcps_wires_stdio_and_rejects_http() {
        use atm_core::seat::{McpServer, McpSource};
        use std::collections::BTreeMap;

        let disabled = vec!["personal_one".to_string(), "dotted.srv".to_string()];
        let mcps = vec![ResolvedMcp {
            name: "seat-probe".parse().unwrap(),
            source: McpSource::Shared,
            server: McpServer::Stdio {
                command: "/abs/node".into(),
                args: vec!["/abs/server.js".into()],
                env: BTreeMap::from([("API_KEY".into(), "k\"1".into())]),
            },
        }];

        assert_eq!(
            seat_args(&disabled, &mcps).unwrap(),
            [
                "--disable",
                "apps",
                "--disable",
                "plugins",
                "-c",
                "mcp_servers.personal_one.enabled=false",
                "-c",
                "mcp_servers.\"dotted.srv\".enabled=false",
                "-c",
                "mcp_servers.seat-probe.command=\"/abs/node\"",
                "-c",
                "mcp_servers.seat-probe.args=[\"/abs/server.js\"]",
                "-c",
                "mcp_servers.seat-probe.env={API_KEY=\"k\\\"1\"}",
            ]
        );

        let http = vec![ResolvedMcp {
            name: "remote".parse().unwrap(),
            source: McpSource::Shared,
            server: McpServer::Http {
                url: "https://mcp.example/sse".into(),
                headers: BTreeMap::new(),
            },
        }];
        let err = seat_args(&[], &http).unwrap_err();
        assert!(err.contains("codex") && err.contains("HTTP"), "{err}");
    }
}
