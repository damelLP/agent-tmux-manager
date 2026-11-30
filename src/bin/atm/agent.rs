//! Thin, one-shot named-agent RPC commands. No local tmux fallback or retry.

use super::output::stdout;
use atm_org::DecisionId;
use atmd::org::agent_handover::{HandoverParams, HandoverResult, AFTER_SAVE};
use atmd::org::agents::*;
use clap::{Subcommand, ValueEnum};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AgentFormat {
    Text,
    Json,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AgentListFormat {
    Table,
    Json,
}

const BARE_NAME_HELP: &str =
    "Bare seat name. The project comes from --project-root or the current directory.";

#[derive(Debug, Subcommand)]
pub enum AgentAction {
    /// Start a named agent from its role in a new tmux pane
    Up {
        #[arg(value_parser = parse_name, help = BARE_NAME_HELP)]
        name: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Direct owner hire approval for this seat and role file (dN).
        #[arg(long)]
        hire: Option<DecisionId>,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Register an existing pane as a named agent without restarting its program
    Adopt {
        #[arg(value_parser = parse_name, help = BARE_NAME_HELP)]
        name: String,
        #[arg(value_parser = parse_pane)]
        pane: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Clear an agent's current context in its existing pane
    Clear {
        #[arg(value_parser = super::agent_target::parse_agent)]
        agent: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Clear timeout in milliseconds (5000..=120000).
        #[arg(long, default_value_t = 30_000, value_parser = clap::value_parser!(u64).range(5_000..=120_000))]
        timeout_ms: u64,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Switch a running pi agent's model without clearing its conversation
    Model {
        #[arg(value_parser = super::agent_target::parse_agent, value_name = "SEAT")]
        agent: String,
        /// Exact provider/model ID, without a thinking suffix.
        model: String,
        /// pi thinking level, applied after the model has switched.
        #[arg(long)]
        effort: Option<String>,
        /// Reason to record in the organisation journal.
        #[arg(long)]
        why: Option<String>,
        #[arg(long, default_value_t = 30_000, value_parser = clap::value_parser!(u64).range(5_000..=120_000))]
        timeout_ms: u64,
    },
    /// Ask an agent to save its state to its memory file, then clear its context
    Handover {
        #[arg(value_parser = super::agent_target::parse_agent)]
        agent: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, default_value_t = 600_000, value_parser = clap::value_parser!(u64).range(30_000..=1_800_000))]
        timeout_ms: u64,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Restart an agent in a new pane, closing its old pane if present
    Respawn {
        /// Wait for a verified handover save before replacing the pane.
        #[arg(long)]
        save: bool,
        /// With --save, how long to wait for the save (default: 600000 ms).
        #[arg(long, requires = "save", default_value_t = 600_000, value_parser = clap::value_parser!(u64).range(30_000..=1_800_000))]
        timeout_ms: u64,
        #[arg(value_parser = super::agent_target::parse_agent)]
        agent: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Take an agent down, leaving its pane open unless --kill is passed
    Down {
        #[arg(value_parser = super::agent_target::parse_agent)]
        agent: String,
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Close the pane and its program. A released pane cannot use ATM Owner authority.
        #[arg(long)]
        kill: bool,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// Find a registered seat by its exact project/name, without naming its machine
    Find {
        name: AgentId,
        #[arg(long, value_enum, default_value = "text")]
        format: AgentFormat,
    },
    /// List named agents and their status, optionally filtered by project
    List {
        #[arg(long)]
        project_root: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "table")]
        format: AgentListFormat,
    },
}

fn parse_name(name: &str) -> Result<String, String> {
    "validation"
        .parse()
        .and_then(|project| AgentId::new(project, name))
        .map(|agent| agent.name)
        .map_err(|error| format!("{error}; use the bare seat name; the project comes from --project-root or the current directory"))
}

fn parse_pane(pane: &str) -> Result<String, String> {
    atmd::control::reservation::PaneId::parse(pane)
        .map(|pane| pane.to_string())
        .map_err(|error| error.to_string())
}

fn absolute_root(root: Option<PathBuf>) -> io::Result<PathBuf> {
    match root {
        Some(root) if root.is_absolute() => Ok(root),
        Some(root) => Ok(std::env::current_dir()?.join(root)),
        None => std::env::current_dir(),
    }
}

async fn request<P: Serialize, R: DeserializeOwned + Serialize>(
    method: &str,
    params: P,
    seconds: u64,
) -> anyhow::Result<Value> {
    let value = super::rpc::call(
        method,
        serde_json::to_value(params)?,
        Duration::from_secs(seconds),
    )
    .await?;
    // Decode the method-owned result, while allowing additive wire fields.
    let result: R = serde_json::from_value(value)?;
    Ok(serde_json::to_value(result)?)
}

fn cell(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "-".into(),
        Some(Value::String(text)) => text
            .replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r"),
        Some(value) => value.to_string(),
    }
}

fn row(value: &Value, columns: &[&str]) -> String {
    columns
        .iter()
        .map(|key| {
            if *key == "cost_usd" {
                value
                    .get(key)
                    .and_then(Value::as_f64)
                    .map(|cost| format!("{cost:.6}"))
                    .unwrap_or_else(|| "-".into())
            } else if *key == "reason"
                && value.get("held_twice").and_then(Value::as_bool) == Some(true)
            {
                let reason = value
                    .get(key)
                    .filter(|reason| reason.as_str().is_some_and(|text| !text.is_empty()));
                reason.map_or_else(
                    || "held twice".into(),
                    |reason| format!("{}; held twice", cell(Some(reason))),
                )
            } else {
                cell(value.get(key))
            }
        })
        .collect::<Vec<_>>()
        .join("\t")
}

async fn cmd_find(name: AgentId, format: AgentFormat) -> anyhow::Result<()> {
    let name = name.to_string();
    let result = super::rpc::call_existing(
        "agent.find",
        serde_json::json!({"name": name}),
        Duration::from_secs(8),
    )
    .await
    .unwrap_or(Value::Null);
    let status = result
        .as_object()
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.get("status"))
        .and_then(Value::as_str);
    let (status, text) = match status {
        Some("found") => ("found", name.as_str()),
        Some("not_found") => ("not_found", "not found"),
        Some("ambiguous") => ("ambiguous", "ambiguous"),
        _ => ("unavailable", "unavailable"),
    };
    stdout(|out| {
        match format {
            AgentFormat::Json => writeln!(out, "{}", serde_json::json!({"status": status}))?,
            AgentFormat::Text => writeln!(out, "{text}")?,
        }
        Ok(())
    })
}

pub async fn cmd_agent(action: AgentAction) -> anyhow::Result<()> {
    cmd_agent_with_lookup_budget(action, super::agent_target::AGENT_LIST_TIMEOUT).await
}

pub(super) async fn cmd_agent_with_lookup_budget(
    action: AgentAction,
    lookup_budget: Duration,
) -> anyhow::Result<()> {
    let show_release_note = matches!(&action, AgentAction::Down { kill: false, .. });
    let saved_respawn = matches!(&action, AgentAction::Respawn { save: true, .. });
    let (value, json, columns, list) = match action {
        AgentAction::Up {
            name,
            project_root,
            hire,
            format,
        } => (
            request::<_, UpResult>(
                "agent.up",
                UpParams {
                    name,
                    project_root: absolute_root(project_root)?,
                    caller_server: None,
                    hire,
                },
                85,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            &["agent_id", "pane", "state"][..],
            false,
        ),
        AgentAction::Adopt {
            name,
            pane,
            project_root,
            format,
        } => (
            request::<_, AdoptResult>(
                "agent.adopt",
                AdoptParams {
                    name,
                    pane,
                    project_root: absolute_root(project_root)?,
                    caller_server: None,
                },
                55,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            &["agent_id", "state"][..],
            false,
        ),
        AgentAction::Clear {
            agent,
            project_root,
            timeout_ms,
            format,
        } => (
            request::<_, ClearResult>(
                "agent.clear",
                ClearParams {
                    agent: super::agent_target::agent(&agent, project_root, lookup_budget).await?,
                    timeout_ms,
                },
                timeout_ms.div_ceil(1000) + 25,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            &["agent_id", "session_id"][..],
            false,
        ),
        AgentAction::Model {
            agent,
            model,
            effort,
            why,
            timeout_ms,
        } => (
            request::<_, ClearResult>(
                "agent.model",
                ModelParams {
                    agent: super::agent_target::agent(&agent, None, lookup_budget).await?,
                    model,
                    effort,
                    reason: why,
                    timeout_ms,
                },
                timeout_ms.div_ceil(1000) + 25,
            )
            .await?,
            false,
            &["agent_id", "session_id"][..],
            false,
        ),
        AgentAction::Handover {
            agent,
            project_root,
            timeout_ms,
            format,
        }
        | AgentAction::Respawn {
            agent,
            project_root,
            timeout_ms,
            format,
            save: true,
        } => (
            request::<_, HandoverResult>(
                "agent.handover",
                HandoverParams {
                    agent: super::agent_target::agent(&agent, project_root, lookup_budget).await?,
                    timeout_ms,
                    respawn: saved_respawn,
                    caller_server: None,
                },
                // The save, what the daemon may take after it (the wait for
                // a clear, then the clear), then room for the transport.
                timeout_ms.div_ceil(1000) + AFTER_SAVE.as_secs() + 10,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            if saved_respawn {
                &["agent_id", "state", "pane", "session_id", "message_id"][..]
            } else {
                &["agent_id", "state", "session_id", "message_id"][..]
            },
            false,
        ),
        AgentAction::Respawn {
            agent,
            project_root,
            format,
            ..
        } => (
            request::<_, RespawnResult>(
                "agent.respawn",
                RespawnParams {
                    agent: super::agent_target::agent(&agent, project_root, lookup_budget).await?,
                    caller_server: None,
                },
                85,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            &["agent_id", "pane"][..],
            false,
        ),
        AgentAction::Down {
            agent,
            project_root,
            kill,
            format,
        } => (
            request::<_, DownResult>(
                "agent.down",
                DownParams {
                    agent: super::agent_target::agent(&agent, project_root, lookup_budget).await?,
                    kill,
                },
                55,
            )
            .await?,
            matches!(format, AgentFormat::Json),
            &["agent_id"][..],
            false,
        ),
        AgentAction::Find { name, format } => return cmd_find(name, format).await,
        AgentAction::List {
            project_root,
            format,
        } => (
            request::<_, ListResult>(
                "agent.list",
                ListParams {
                    project_root: project_root
                        .map(|root| absolute_root(Some(root)))
                        .transpose()?,
                },
                20,
            )
            .await?,
            matches!(format, AgentListFormat::Json),
            &[
                "agent_id",
                "state",
                "activity",
                "pane",
                "session_id",
                "harness",
                "model",
                "cost_usd",
                "reason",
            ][..],
            true,
        ),
    };
    if !json {
        if let Some(warning) = value.get("warning").and_then(Value::as_str) {
            let _ = writeln!(
                io::stderr().lock(),
                "Warning: {}",
                super::msg::escaped(warning, false)
            );
        }
    }
    stdout(|out| {
        if json {
            writeln!(out, "{value}")?;
        } else if list {
            writeln!(
                out,
                "AGENT\tSTATE\tACTIVITY\tPANE\tSESSION\tHARNESS\tMODEL\tCOST\tREASON"
            )?;
            if let Some(rows) = value.as_array() {
                for value in rows {
                    writeln!(out, "{}", row(value, columns))?;
                }
            }
        } else {
            writeln!(out, "{}", row(&value, columns))?;
            if show_release_note {
                writeln!(
                    out,
                    "Releasing a seat can leave its pane and program running. A released pane cannot use ATM Owner authority. Use --kill when taking the seat down if you want its pane closed."
                )?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_twice_reason_keeps_the_escaped_table_cell_and_unmodified_json() {
        let plain = serde_json::json!({"agent_id":"p/worker", "state":"down", "reason":"one\ttwo\nend\\path"});
        let old: AgentListEntry = serde_json::from_value(plain.clone()).unwrap();
        assert!(!old.held_twice);
        assert!(serde_json::to_value(old)
            .unwrap()
            .get("held_twice")
            .is_none());
        let columns = ["agent_id", "reason"];
        assert_eq!(row(&plain, &columns), "p/worker\tone\\ttwo\\nend\\\\path");
        let mut marked = plain.clone();
        marked["held_twice"] = serde_json::json!(true);
        assert_eq!(
            row(&marked, &columns),
            "p/worker\tone\\ttwo\\nend\\\\path; held twice"
        );
        assert_eq!(marked["reason"], plain["reason"]);
        marked["reason"] = Value::Null;
        assert_eq!(row(&marked, &columns), "p/worker\theld twice");
        assert_eq!(
            row(
                &serde_json::json!({"agent_id":"p/worker", "reason":null}),
                &columns
            ),
            "p/worker\t-"
        );
    }
}
