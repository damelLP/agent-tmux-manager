//! ATM — Agent Tmux Manager
//!
//! CLI + TUI for managing coding agents in tmux.
//!
//! # Usage
//!
//! ```text
//! atm                        # Launch TUI dashboard
//! atm --pick                 # Pick mode - exit after jumping to a session
//! atm spawn                  # Spawn a new coding agent
//! atm role coordinator      # Tag the caller's pane as coordinator
//! atm kill <session-id>      # Kill an agent
//! atm interrupt <session-id> # Send SIGINT to an agent
//! atm send <session-id> <text> # Send text to agent pane
//! atm list                   # List agents (tab-separated)
//! atm status                 # One-line summary for tmux status bar
//! atm setup                  # Configure agent integrations
//! atm uninstall              # Remove hooks
//! ```

use std::fs::{self, OpenOptions};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

#[cfg(test)]
static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());
use tracing_subscriber::EnvFilter;

use atm_tui::app::App;
use atm_tui::client::DaemonClient;
use atm_tui::daemon;
use atm_tui::input::{ClientCommand, Event};
use atm_tui::setup;
use atm_tui::tmux;

mod agent;
mod agent_target;
mod away;
mod channels;
mod chat;
mod chat_entry;
mod cli;
mod decide;
mod me;
mod msg;
mod org;
mod output;
mod peer;
mod post;
mod post_files;
mod relay;
mod report;
pub mod rpc;
mod spawn;
mod task;
mod tui;
mod tui_decision_popup;
mod tui_decisions;
#[cfg(test)]
mod tui_decisions_tests;
mod tui_work;
mod workspace;
use cli::{cmd_interrupt, cmd_kill, cmd_list, cmd_peek, cmd_reply, cmd_role, cmd_send, cmd_status};
use spawn::cmd_spawn;
use tui::{
    cleanup_terminal, run_event_loop, setup_terminal, spawn_beads_task, spawn_capture_task,
    spawn_filter_task, spawn_keyboard_task, spawn_role_task,
};
use workspace::{cmd_workspace, cmd_workspace_attach};

// ============================================================================
// CLI Arguments
// ============================================================================

/// ATM — Agent Tmux Manager for coding-agent harnesses
#[derive(Parser, Debug)]
#[command(name = "atm")]
#[command(about = "Manage coding agents in tmux")]
#[command(version)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Pick mode: exit after jumping to a session (fzf-style picker)
    #[arg(long, short = 'p', global = true)]
    pick: bool,

    /// Only show agents whose tmux pane belongs to this tmux session
    #[arg(long)]
    tmux_session: Option<String>,

    /// Compact sidebar mode: vertical layout for narrow panes
    #[arg(long)]
    compact: bool,
}

#[cfg(test)]
mod agent_contract_tests {
    use super::*;

    #[test]
    fn all_six_named_agent_commands_have_help_and_parse() {
        for (action, operands) in [
            ("up", vec!["lead"]),
            ("adopt", vec!["lead", "%7"]),
            ("clear", vec!["project/lead"]),
            ("respawn", vec!["project/lead"]),
            ("down", vec!["project/lead"]),
            ("list", vec![]),
        ] {
            let help = Args::try_parse_from(["atm", "agent", action, "--help"]).unwrap_err();
            assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp, "{action}");
            let mut args = vec!["atm", "agent", action];
            args.extend(operands);
            assert!(Args::try_parse_from(args).is_ok(), "{action}");
        }
    }

    #[test]
    fn clear_help_shows_timeout_range_and_default() {
        let help = Args::try_parse_from(["atm", "agent", "clear", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        assert!(text.contains("5000..=120000"), "{text}");
        assert!(text.contains("[default: 30000]"), "{text}");
    }

    #[test]
    fn agent_names_are_validated_by_clap() {
        for action in ["up", "adopt"] {
            for (name, valid) in [
                ("", false),
                ("../lead", false),
                ("a/b", false),
                ("Lead", false),
                ("léad", false),
                ("-lead", false),
                (" lead", false),
                ("owner", false),
                ("system", false),
                ("012345678901234567890123456789012", false),
                ("lead-", true),
                ("0", true),
                ("01234567890123456789012345678901", true),
            ] {
                let mut args = vec!["atm", "agent", action, name];
                if action == "adopt" {
                    args.push("%0");
                }
                let result = Args::try_parse_from(args);
                assert_eq!(result.is_ok(), valid, "{action}: {name:?}");
                if let Err(error) = result {
                    assert_eq!(error.exit_code(), 2);
                }
            }
        }
    }

    #[test]
    fn up_and_adopt_explain_bare_seat_names() {
        for (action, extra) in [("up", &[][..]), ("adopt", &["%7"][..])] {
            let mut args = vec!["atm", "agent", action, "project/lead"];
            args.extend_from_slice(extra);
            args.extend_from_slice(&["--project-root", "fixture"]);
            let error = Args::try_parse_from(&args).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            assert_eq!(error.exit_code(), 2);
            let text = error.to_string();
            assert!(text.contains("invalid agent name"), "{text}");
            assert!(
                text.contains("use the bare seat name; the project comes from --project-root or the current directory"),
                "{text}"
            );
            args[3] = "lead";
            assert!(Args::try_parse_from(args).is_ok(), "{action}");
        }
        assert!(Args::try_parse_from(["atm", "agent", "clear", "project/lead"]).is_ok());
    }

    #[test]
    fn up_and_adopt_show_bare_seat_names_in_help() {
        for action in ["up", "adopt"] {
            let help = Args::try_parse_from(["atm", "agent", action, "--help"]).unwrap_err();
            assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
            let text = help.to_string();
            let arguments = text.split_once("Arguments:").unwrap().1;
            let name_help = arguments.split("\n\n").next().unwrap();
            let normalized = name_help.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(normalized.contains(
                "<NAME> Bare seat name. The project comes from --project-root or the current directory."
            ), "{action}: {text}");
        }
    }

    #[test]
    fn agent_panes_are_validated_by_clap() {
        for (pane, valid) in [
            ("%0", true),
            ("%7", true),
            ("%123456789012345678901234567890", true),
            ("%00", false),
            ("%07", false),
            ("7", false),
            ("%", false),
            ("%+7", false),
            ("%-7", false),
            ("%٧", false),
            (" %7", false),
            ("%7\n", false),
            ("%7; kill-pane", false),
            ("session:0.1", false),
        ] {
            let result = Args::try_parse_from(["atm", "agent", "adopt", "lead", pane]);
            assert_eq!(result.is_ok(), valid, "{pane:?}");
            if let Err(error) = result {
                assert_eq!(error.exit_code(), 2);
            }
        }
    }

    /// Changing only one side's validation or default must not leave a CLI
    /// value that the daemon rejects, or silently default to a different budget.
    #[tokio::test]
    async fn clear_parser_and_daemon_validation_stay_in_sync() {
        tokio::time::timeout(Duration::from_secs(60), async {
            use atmd::server::methods::{router, CallContext, CallerId, MethodServices};
            use serde_json::json;

            let (send, _receive) = mpsc::channel(1);
            let (events, _) = tokio::sync::broadcast::channel(1);
            let registry = atmd::registry::RegistryHandle::new(send, events);
            let router = router(MethodServices::new(registry)).unwrap();
            for timeout in [0, 1, 4999, 5000, 30000, 120000, 120001, u64::MAX] {
                let value = timeout.to_string();
                let cli = Args::try_parse_from([
                    "atm",
                    "agent",
                    "clear",
                    "project/lead",
                    "--timeout-ms",
                    &value,
                ]);
                let error = router
                    .call(
                        CallContext {
                            client_id: CallerId("validation".into()),
                            from_pane: None,
                        },
                        "agent.clear",
                        json!({"agent":"project/lead", "timeout_ms":timeout}),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.0.code,
                    if cli.is_ok() {
                        "unavailable"
                    } else {
                        "invalid_params"
                    },
                    "{timeout}: {cli:?}"
                );
            }
            let cli = Args::try_parse_from(["atm", "agent", "clear", "project/lead"]).unwrap();
            let Some(Command::Agent {
                action: agent::AgentAction::Clear { timeout_ms, .. },
            }) = cli.command
            else {
                panic!("expected the clear command");
            };
            let daemon: atmd::org::agents::ClearParams =
                serde_json::from_value(json!({"agent":"project/lead"})).unwrap();
            assert_eq!(timeout_ms, daemon.timeout_ms);
            assert_eq!(timeout_ms, 30_000);
        })
        .await
        .expect("clear validation parity did not finish within its hang guard");
    }

    #[test]
    fn clear_rejects_bad_ids_and_timeout_bounds() {
        for args in [
            vec!["atm", "agent", "clear", "project/lead", "--timeout-ms", "0"],
            vec!["atm", "agent", "clear", "project/lead", "--timeout-ms", "1"],
            vec![
                "atm",
                "agent",
                "clear",
                "project/lead",
                "--timeout-ms",
                "4999",
            ],
            vec![
                "atm",
                "agent",
                "clear",
                "project/lead",
                "--timeout-ms",
                "120001",
            ],
        ] {
            let error = Args::try_parse_from(args).unwrap_err();
            assert_eq!(error.exit_code(), 2);
        }
        for timeout in ["5000", "120000"] {
            assert!(Args::try_parse_from([
                "atm",
                "agent",
                "clear",
                "project/lead",
                "--timeout-ms",
                timeout
            ])
            .is_ok());
        }
    }
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show your identity, instructions, handover, unread work and reporting command
    Me(me::MeArgs),
    /// Show the organisation, reporting lines, open work and what needs you
    Org(org::OrgArgs),
    /// List host-qualified seats in the opt-in peer directory
    Peer {
        #[command(subcommand)]
        action: peer::PeerAction,
    },
    /// Evaluate task outcomes, time, owner step-ins, cost and change trends
    Report(report::ReportArgs),
    /// Create, assign, inspect and review durable tasks
    Task(task::TaskArgs),
    /// Record the owner's answer to a decision
    Decide(decide::DecideArgs),
    /// Show, set or clear the designated recorder of provisional spoken answers
    Relay(relay::RelayArgs),
    /// List, request or withdraw durable decisions
    Decisions(decide::DecisionsArgs),
    /// Tell the daemon you will not answer: agents go on under the away rules
    Away(away::SwitchArgs),
    /// Tell the daemon you are back: nothing more is decided for you
    Back(away::SwitchArgs),
    /// Send, acknowledge or resolve durable messages
    Msg {
        #[command(subcommand)]
        action: msg::MsgAction,
    },
    /// Create, edit or remove a channel post
    Post(post::PostArgs),
    /// Toggle your reaction to a post
    React(post::ReactArgs),
    /// List channels
    Channels(channels::ChannelsArgs),
    /// Read one page of channel or thread history
    History(channels::HistoryArgs),
    /// Mark messages in your inbox read by post or wake ID
    Ack(msg::AckArgs),
    /// Retry or cancel a held wake
    Wake {
        #[command(subcommand)]
        action: msg::WakeAction,
    },
    /// Read messages without marking them read
    Inbox(msg::InboxArgs),
    /// Talk and read durable messages in a separate terminal screen
    Chat(chat_entry::ChatArgs),
    /// Manage durable named agents through the daemon
    Agent {
        #[command(subcommand)]
        action: agent::AgentAction,
    },
    /// Configure supported harness integrations for atm
    Setup,
    /// Remove atm integrations from supported harnesses
    Uninstall,
    /// Spawn a coding agent in a tmux pane
    ///
    /// Splits the pane given by -t, else the pane atm runs in ($TMUX_PANE),
    /// and prints the new pane's id (e.g. %12) as soon as it exists.
    Spawn {
        /// Harness to launch (e.g., claude, pi, codex, amp, qwen, gemini). Defaults to [harness].default in config, or claude.
        #[arg(long = "harness", short = 'H')]
        harness: Option<String>,
        /// Model to use (e.g., opus, sonnet, haiku)
        #[arg(long, short = 'm')]
        model: Option<String>,
        /// Working directory for the new agent
        #[arg(long, short = 'w')]
        worktree: Option<String>,
        /// Split direction: left, right, above, below
        #[arg(long, short = 'd', default_value = "below")]
        direction: SpawnDirection,
        /// Size of the new pane (e.g., "30%", "50%")
        #[arg(long, short = 's', default_value = "50%")]
        size: String,
        /// Target pane to split from (e.g., "%5"). Defaults to $TMUX_PANE. Passed by tmux keybindings via #{pane_id}.
        #[arg(long, short = 't')]
        target_pane: Option<String>,
        /// Output format: the new pane's id, or JSON {pane, harness, cwd}
        #[arg(long, short = 'f', default_value = "text")]
        format: SpawnFormat,
        /// First prompt, passed as the agent's last argument (claude, pi and codex only). One line: put a long brief in a file
        #[arg(long)]
        prompt: Option<String>,
    },
    /// Tag a pane as coordinator, or clear its tag; defaults to $TMUX_PANE
    Role {
        /// Role to set (coordinator only)
        #[arg(value_parser = ["coordinator"], required_unless_present = "clear", conflicts_with = "clear")]
        role: Option<String>,
        /// Remove the pane's role tag
        #[arg(long)]
        clear: bool,
        /// Session ID prefix or tmux pane ID; pane IDs need no daemon
        #[arg(long, short = 't')]
        target: Option<String>,
    },
    /// Kill an agent and close its tmux pane
    Kill {
        /// Session ID (short form, e.g., "a1b2c3d4") or tmux pane ID (e.g., "%5")
        target: String,
    },
    /// Send SIGINT to interrupt an agent's current turn
    Interrupt {
        /// Session ID (short form) or tmux pane ID
        target: String,
    },
    /// Send text to an agent's tmux pane
    ///
    /// Pastes the text, then presses Enter, as if the user typed it: `/clear`
    /// runs, and a half-typed draft in the input merges with the text. Refuses
    /// a session waiting on a dialog (answer it with `atm reply`), a subagent
    /// that shares its lead's pane, a pane in copy mode, and multi-line text
    /// for a program that didn't ask for bracketed paste (tmux 3.7 and later
    /// report this; with older tmux, multi-line text is sent).
    Send {
        /// Session ID (short form) or tmux pane ID
        target: String,
        /// Text to send
        text: String,
    },
    /// List agents for scripting
    List {
        /// Output format
        #[arg(long, short = 'f', default_value = "table")]
        format: ListFormat,
        /// Filter by status (working, idle, attention)
        #[arg(long)]
        status: Option<String>,
        /// Filter by project name
        #[arg(long)]
        project: Option<String>,
    },
    /// Show the visible content of an agent's tmux pane
    Peek {
        /// Session ID (short form) or tmux pane ID
        target: String,
        /// Only show the last N lines
        #[arg(long, short = 'n')]
        tail: Option<usize>,
        /// Extract just the active prompt (auto-detects boundaries)
        #[arg(long)]
        prompt: bool,
    },
    /// Reply to an agent's interactive prompt
    Reply {
        /// Session ID (short form) or tmux pane ID
        target: String,
        /// Option number to select (1-based), or omit to just press Enter
        #[arg(long, short = 'o')]
        option: Option<usize>,
        /// Shortcut: accept/allow (press Enter on current selection)
        #[arg(long, short = 'y', conflicts_with = "option")]
        yes: bool,
        /// Shortcut: reject/deny (press Escape)
        #[arg(long, short = 'n', conflicts_with = "option", conflicts_with = "yes")]
        no: bool,
    },
    /// One-line status summary (for tmux status bar)
    Status,
    /// Launch or attach to a tmux workspace with ATM sidebar
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Apply a layout template
    Layout {
        /// Layout name: solo, pair, squad, grid, or a custom name
        name: String,
        /// Create a new tmux session instead of a window
        #[arg(long)]
        session: Option<String>,
        /// Split the current pane in-place (default: create new window)
        #[arg(long)]
        in_place: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum WorkspaceAction {
    /// Create a new tmux workspace with ATM sidebar, agent, and shell
    Create {
        /// Session name (default: current directory basename)
        #[arg(long)]
        name: Option<String>,
        /// Use isolated tmux server (separate from your main tmux)
        #[arg(long)]
        isolate: bool,
        /// Include an editor pane alongside the agent
        #[arg(long)]
        editor: bool,
    },
    /// Inject ATM sidebar into an existing tmux session
    Attach {
        /// Target session name (default: most recently attached session)
        session: Option<String>,
        /// Use isolated tmux server (-L atm-<name>)
        #[arg(long)]
        isolate: bool,
    },
}

#[derive(Debug, Clone, ValueEnum)]
enum SpawnDirection {
    Left,
    Right,
    Above,
    Below,
}

impl From<SpawnDirection> for atm_tmux::PaneDirection {
    fn from(d: SpawnDirection) -> Self {
        match d {
            SpawnDirection::Left => atm_tmux::PaneDirection::Left,
            SpawnDirection::Right => atm_tmux::PaneDirection::Right,
            SpawnDirection::Above => atm_tmux::PaneDirection::Above,
            SpawnDirection::Below => atm_tmux::PaneDirection::Below,
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
enum SpawnFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, ValueEnum)]
enum ListFormat {
    Table,
    Json,
    Ids,
}

// ============================================================================
// Logging Setup
// ============================================================================

fn create_log_file() -> Option<std::fs::File> {
    create_log_file_with_warning(|warning| eprintln!("{warning}"))
}

fn create_log_file_with_warning(warn: impl FnOnce(String)) -> Option<std::fs::File> {
    let log_dir = atmd::eventlog::state_dir();

    if let Err(e) = fs::create_dir_all(&log_dir) {
        warn(format!(
            "Warning: Failed to create log directory {log_dir:?}: {e}"
        ));
        return None;
    }

    let log_path = log_dir.join("tui.log");

    match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(file) => Some(file),
        Err(e) => {
            warn(format!(
                "Warning: Failed to open log file {log_path:?}: {e}"
            ));
            None
        }
    }
}

// ============================================================================
// Main Entry Point
// ============================================================================

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    match run().await {
        Err(error)
            if error
                .chain()
                .any(|cause| cause.is::<output::StdoutClosed>()) =>
        {
            Ok(std::process::ExitCode::from(141))
        }
        result => result.map(|()| std::process::ExitCode::SUCCESS),
    }
}

async fn run() -> Result<()> {
    let args = Args::parse();

    // Handle subcommands first (before TUI initialization)
    match args.command {
        Some(Command::Me(args)) => return me::cmd_me(args).await,
        Some(Command::Org(args)) => return org::cmd_org(args).await,
        Some(Command::Peer { action }) => return peer::cmd_peer(action).await,
        Some(Command::Report(args)) => return report::cmd_report(args).await,
        Some(Command::Task(args)) => return task::cmd_task(args).await,
        Some(Command::Decide(args)) => return decide::cmd_decide(args).await,
        Some(Command::Relay(args)) => return relay::cmd_relay(args).await,
        Some(Command::Decisions(args)) => return decide::cmd_decisions(args).await,
        Some(Command::Away(args)) => return away::cmd_away(args).await,
        Some(Command::Back(args)) => return away::cmd_back(args).await,
        Some(Command::Msg { action }) => return msg::cmd_msg(action).await,
        Some(Command::Post(args)) => return post::cmd_post(args).await,
        Some(Command::React(args)) => return post::cmd_react(args).await,
        Some(Command::Channels(args)) => return channels::cmd_channels(args).await,
        Some(Command::History(args)) => return channels::cmd_history(args).await,
        Some(Command::Ack(args)) => return msg::cmd_ack(args, msg::WakeNames::Final).await,
        Some(Command::Wake { action }) => {
            return msg::cmd_wake(action, msg::WakeNames::Final).await
        }
        Some(Command::Inbox(args)) => return msg::cmd_inbox(args).await,
        Some(Command::Chat(args)) => return chat_entry::cmd_chat(args).await,
        Some(Command::Agent { action }) => return agent::cmd_agent(action).await,
        Some(Command::Setup) => {
            return Ok(setup::setup()?);
        }
        Some(Command::Uninstall) => {
            return Ok(setup::uninstall()?);
        }
        Some(Command::Spawn {
            harness,
            model,
            worktree,
            direction,
            size,
            target_pane,
            format,
            prompt,
        }) => {
            return cmd_spawn(
                harness,
                model,
                worktree,
                direction,
                size,
                target_pane,
                format,
                prompt,
            )
            .await;
        }
        Some(Command::Role { role, target, .. }) => {
            return cmd_role(target, role.is_some()).await;
        }
        Some(Command::Kill { target }) => {
            return cmd_kill(target).await;
        }
        Some(Command::Interrupt { target }) => {
            return cmd_interrupt(target).await;
        }
        Some(Command::Send { target, text }) => {
            return cmd_send(target, text).await;
        }
        Some(Command::List {
            format,
            status,
            project,
        }) => {
            return cmd_list(format, status, project).await;
        }
        Some(Command::Peek {
            target,
            tail,
            prompt,
        }) => {
            return cmd_peek(target, tail, prompt).await;
        }
        Some(Command::Reply {
            target,
            option,
            yes,
            no,
        }) => {
            return cmd_reply(target, option, yes, no).await;
        }
        Some(Command::Status) => {
            return cmd_status().await;
        }
        Some(Command::Workspace { action }) => {
            return match action {
                WorkspaceAction::Create {
                    name,
                    isolate,
                    editor,
                } => cmd_workspace(name, isolate, editor).await,
                WorkspaceAction::Attach { session, isolate } => {
                    cmd_workspace_attach(session, isolate).await
                }
            };
        }
        Some(Command::Layout {
            name,
            session,
            in_place,
        }) => {
            let layout =
                atm_tmux::layout::load_layout(&name, None).map_err(|e| anyhow::anyhow!("{e}"))?;

            let target = if let Some(ref session_name) = session {
                atm_tmux::layout::LayoutTarget::NewSession(session_name.clone())
            } else if in_place {
                let pane_id = std::env::var("TMUX_PANE")
                    .map_err(|_| anyhow::anyhow!("TMUX_PANE not set — are you in tmux?"))?;
                atm_tmux::layout::LayoutTarget::CurrentPane(pane_id)
            } else {
                atm_tmux::layout::LayoutTarget::NewWindow(Some(name.clone()))
            };

            let client = atm_tmux::RealTmuxClient::new();
            let result = atm_tmux::layout::apply_layout(&client, &layout, target)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;

            for (role, panes) in &result.panes {
                println!("{role:?}: {}", panes.join(", "));
            }
            return Ok(());
        }
        None => {}
    }

    // Initialize logging
    let log_file = create_log_file();

    if let Some(file) = log_file {
        let writer = Mutex::new(file);

        let filter =
            EnvFilter::from_default_env().add_directive("atm=info".parse().unwrap_or_else(|_| {
                tracing_subscriber::filter::Directive::from(tracing::Level::INFO)
            }));

        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("off"))
            .init();
    }

    info!(pick_mode = args.pick, "ATM TUI starting...");

    if args.pick && !tmux::is_in_tmux() {
        bail!("--pick mode requires running inside tmux");
    }

    if let Err(e) = daemon::ensure_daemon_running() {
        bail!("Failed to ensure daemon is running: {e}");
    }

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    let (command_tx, command_rx) = mpsc::unbounded_channel::<ClientCommand>();
    let control = daemon::ControlHandle::new(command_tx.clone());
    let cancel_token = CancellationToken::new();

    let mut terminal = match setup_terminal() {
        Ok(t) => t,
        Err(e) => {
            error!(error = %e, "Failed to initialize terminal");
            return Err(e.into());
        }
    };

    let mut app = if args.pick {
        App::with_pick_mode()
    } else if let Some(ref session) = args.tmux_session {
        App::with_tmux_session_filter(session.clone())
    } else {
        App::new()
    };
    app.compact = args.compact;

    let daemon_client =
        DaemonClient::with_defaults(event_tx.clone(), command_rx, cancel_token.clone());
    let daemon_handle = tokio::spawn(async move {
        daemon_client.run().await;
    });

    let keyboard_handle = spawn_keyboard_task(event_tx.clone(), cancel_token.clone());

    let role_handle = spawn_role_task(control.clone(), event_tx.clone(), cancel_token.clone());

    // Spawn filter task if --tmux-session is set
    let filter_handle = args.tmux_session.map(|session| {
        spawn_filter_task(
            session,
            control.clone(),
            event_tx.clone(),
            cancel_token.clone(),
            rpc::CallerContext::from_env,
        )
    });

    // Spawn the Beads read task; its preview only shows in compact mode
    let (beads_dir_tx, beads_dir_rx) = tokio::sync::watch::channel(None::<String>);
    let beads_handle = app
        .compact
        .then(|| spawn_beads_task(event_tx.clone(), cancel_token.clone(), beads_dir_rx));

    // Create watch channel for selected pane ID and spawn capture polling task
    let (capture_pane_tx, capture_pane_rx) = tokio::sync::watch::channel(None::<String>);
    let capture_handle = spawn_capture_task(
        control.clone(),
        event_tx,
        cancel_token.clone(),
        capture_pane_rx,
    );

    let result = run_event_loop(
        &mut terminal,
        &mut app,
        &mut event_rx,
        &command_tx,
        &control,
        &cancel_token,
        &capture_pane_tx,
        &beads_dir_tx,
    )
    .await;

    cancel_token.cancel();

    let _ = tokio::time::timeout(Duration::from_millis(100), daemon_handle).await;
    let _ = tokio::time::timeout(Duration::from_millis(100), keyboard_handle).await;
    let _ = tokio::time::timeout(Duration::from_millis(100), capture_handle).await;
    let _ = tokio::time::timeout(Duration::from_millis(100), role_handle).await;
    if let Some(handle) = filter_handle {
        let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
    }
    if let Some(handle) = beads_handle {
        let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
    }

    if let Err(e) = cleanup_terminal(&mut terminal) {
        error!(error = %e, "Failed to cleanup terminal");
    }

    info!("ATM TUI stopped");

    result
}
