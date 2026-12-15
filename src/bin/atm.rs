//! `atm`: ask `atmd` to start, stop or restart an agent, and send, answer and read messages.

use atm_cli::agent_file::{
    merge_start_params, parse_agent_file, resolve_relative, resolve_sandbox, AgentFile,
    StartOverrides,
};
use atm_cli::chat::{self, now_ms};
use atm_cli::client;
use atm_cli::stop::{schedules_line as stop_schedules_line, WAIT as STOP_WAIT};
use atm_core::harness::TurnUsage;
use atm_core::id::{AgentId, SeatName, ValidId};
use atm_core::message::Message;
use atm_core::paths::Paths;
use atm_core::seat::{parse_voice, ListEntry, McpSource, SeatView, SkillSource};
use atm_core::step::StepKind;
use atm_protocol::{
    code, AgentStatus, Answer, ChoiceKind, ChoiceSource, ContextUsage, Ended, HealthReport,
    HistoryFileLine, HistoryFileParams, HistoryLine, HistoryParams, InterruptParams, Interrupted,
    ListParams, ListResult, MeResult, PeerHold, PeerListResult, PeerState, PeerSwitchParams,
    PeerSwitchResult, PersonAssistantParams, PersonEntry, PersonListEntry, PersonRemoveParams,
    PersonTzParams, QuietParams, QuietResult, RestartParams, RestartResult, SeatChoice,
    SeatChoicesParams, SeatChoicesResult, SeatNewParams, SeatRmParams, SeatRmResult,
    SeatShowParams, SeatUpdateParams, SeenParams, SeenResult, SendParams, Sent, StartResult,
    StatusLine, StatusParams, StepBody, StepBodyParams, StopParams, StopResult, TraceLine,
    TraceParams, Work,
};
use atm_protocol::{
    ChannelEntry, ChannelParams, ChannelState, ChannelView, Paused, Resumed, ScheduleAddParams,
    ScheduleList, ScheduleListParams, ScheduleRmParams, ScheduleTargetParams, ScheduleView, Status,
    UpdateInstallParams, UpdateStarted, UsageRow, VersionResult, WhenText,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use clap::error::ErrorKind as ClapErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde::{de::DeserializeOwned, Serialize};
use std::borrow::Cow;
use std::ffi::OsString;
use std::fmt::Display;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// How long `atm start` waits for atmd's reply.
const START_WAIT: Duration = Duration::from_secs(15);
/// How long the messaging commands wait for atmd's first reply line.
const FIRST_LINE_WAIT: Duration = Duration::from_secs(15);
/// How long `atm interrupt` waits: atmd waits up to 10 seconds for the agent's worker, then 10 for the turn to end.
const INTERRUPT_WAIT: Duration = Duration::from_secs(25);
/// The most lines `atm trace` prints without `--follow`: a manage agent reads it into its own context.
const TRACE_LINES: usize = 200;
/// The most characters of one trace line printed.
const TRACE_WIDTH: usize = 160;

/// What `--version` prints after the name: the version and, when the build named one, its commit.
fn version_line() -> &'static str {
    static LINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        atm_core::build::describe(atm_core::build::VERSION, atm_core::build::commit())
    })
}

#[derive(Parser, Debug)]
#[command(
    name = "atm",
    version = version_line(),
    about = "Ask atmd to start or stop an agent, and message agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Start an agent and print its id and pid
    Start(StartArgs),
    /// Stop an agent and everything under it, and remove its entry
    Stop {
        /// The agent's id
        id: String,
    },
    /// Start a seat fresh from seat.toml once its current turn ends
    Restart {
        /// The seat's name; omit it to restart yourself from a seat
        #[arg(value_name = "NAME")]
        id: Option<String>,
    },
    /// Send a message and print its id
    Send(SendArgs),
    /// Ask not to be interrupted until the period or this turn ends
    Quiet {
        /// 90s, 20m or 1h, or `off`
        #[arg(value_name = "DURATION|off", allow_hyphen_values = true)]
        duration: String,
    },
    /// Print stored messages, oldest first
    History(HistoryArgs),
    /// Print the running agents: working or idle and for how long, the latest step, model and summary
    List {
        /// Also print the seats that are not running
        #[arg(short, long)]
        all: bool,
        /// Print each agent as one JSON object per line instead (format not yet stable)
        #[arg(long)]
        json: bool,
    },
    /// Print subscription usage and reset times for known harness logins
    Usage {
        /// Print one JSON object per row instead
        #[arg(long)]
        json: bool,
    },
    /// Print seven days of messaging incidents (owner or manage seats only)
    Health,
    /// Print an agent's latest turn: what started it, its steps, and how it ended
    Trace(TraceArgs),
    /// End an agent's current turn; it keeps running, with its context. After yours, it hears from you next
    Interrupt {
        /// The agent's id
        id: String,
    },
    /// Say you have been shown your conversation with ADDRESS up to message ID; print how much is still unseen
    Seen {
        /// The name as shown in the conversation, including the peer suffix for a remote sender
        with: String,
        /// The newest message shown
        #[arg(value_name = "ID")]
        up_to: String,
    },
    /// Print who you are: your login, your agent id, or your seat
    Me,
    /// Print what this `atm` and the running `atmd` were built from: the version and, when known, the commit
    Version,
    /// Have atmd check, build and install one commit of main, restart itself, and go back if that fails
    #[command(
        after_help = "Only the owner can update. Set the checkout in config.toml: [update] repo = \"...\".\n\
            The result arrives as a message. Only channels with a build setting are rebuilt."
    )]
    Update {
        /// The full id of the commit to install: forty hex digits, on main
        commit: String,
        /// Also send the result, with its reason and log, to this agent or @person
        #[arg(long, value_name = "NAME")]
        notify: Vec<String>,
    },
    /// The chat client: agents, profile, conversation and trace in tmux; or run one part alone
    #[command(
        after_help = "atm chat NAME [ARGS] runs the program atm-chat-NAME from PATH: a pane of your own."
    )]
    Chat {
        #[command(subcommand)]
        part: Option<ChatPart>,
    },
    /// Serve the owner's web front end on loopback or manage paired devices
    #[command(after_help = atm_cli::web::DEDICATED_HOST)]
    Web {
        #[command(subcommand)]
        command: Option<WebCommand>,
    },
    /// One line for a tmux status bar: how many agents are working, and how many are blocked on you
    Status {
        /// Print every agent's full status as one JSON object per line instead (format not yet stable)
        #[arg(long)]
        json: bool,
        /// Keep printing each time it changes, until interrupted
        #[arg(long)]
        follow: bool,
    },
    /// Create, change, show, list or remove seats
    #[command(subcommand)]
    Seat(SeatCommand),
    /// Manage people who can message agents and their time zones
    #[command(subcommand)]
    Person(PersonCommand),
    /// Have atmd wake a seat later, once or on a repeat, with a text to act on
    #[command(subcommand)]
    Schedule(ScheduleCommand),
    /// List, inspect, start or stop the owner's chat bridges
    #[command(subcommand)]
    Channel(ChannelCommand),
    /// Switch a paired install off or on (owner only)
    #[command(subcommand)]
    Peer(PeerCommand),
}

#[derive(Subcommand, Debug)]
enum PeerCommand {
    /// Stop crossing messages and requests without removing the pair
    Off { name: ValidId },
    /// Resume the link without replaying settled messages
    On { name: ValidId },
}

#[derive(Subcommand, Debug)]
enum WebCommand {
    /// Print a one-time code to pair a browser
    Pair,
    /// Forget all paired browsers
    Unpair,
}

#[derive(Subcommand, Debug)]
enum ChannelCommand {
    /// Print configured channels and their states
    List,
    /// Read this channel's config and start it
    Start { name: ValidId },
    /// Stop this channel until started or until atmd restarts
    Stop { name: ValidId },
    /// Print this channel's state, command and recent log lines
    Show { name: ValidId },
}

#[derive(Subcommand, Debug)]
enum PersonCommand {
    /// Add a person, or replace their reach (owner only)
    Add {
        /// The person's bare name (without @)
        name: ValidId,
        /// An agent they may reach; repeat for each agent
        #[arg(long, value_name = "AGENT", required = true)]
        reach: Vec<atm_core::id::AgentId>,
        /// Their IANA time zone, such as Asia/Kolkata [default: keep their current zone]
        #[arg(long, value_name = "ZONE")]
        tz: Option<String>,
        /// Their assistant's seat or agent id [default: keep their current assistant]
        #[arg(long, value_name = "AGENT")]
        assistant: Option<ValidId>,
    },
    /// Assign or clear a person's assistant (owner only)
    Assistant {
        /// The person's bare name (without @), or the owner's login
        name: ValidId,
        /// Their assistant's seat, or agent id if seatless
        #[arg(value_name = "AGENT", required_unless_present = "clear")]
        agent: Option<ValidId>,
        /// Remove their assistant
        #[arg(long, conflicts_with = "agent")]
        clear: bool,
    },
    /// Set or clear a person's time zone (owner or that person's assistant)
    Tz {
        /// The person's bare name (without @), or the owner's login
        name: ValidId,
        /// Their IANA time zone, such as Asia/Kolkata
        #[arg(value_name = "ZONE", required_unless_present = "clear")]
        zone: Option<String>,
        /// Remove their time zone
        #[arg(long, conflicts_with = "zone")]
        clear: bool,
    },
    /// Remove a listed person, keeping their history (owner only)
    Remove {
        /// The person's bare name (without @)
        name: ValidId,
    },
    /// List everyone with reach (owner), or just the people you assist without reach (agent)
    List,
}

#[derive(Subcommand, Debug)]
enum ScheduleCommand {
    /// Add a schedule and print it in plain words. A seat adds only for itself and leaves SEAT out
    Add(ScheduleAddArgs),
    /// Print the schedules: when, the next occasion, the last and how it went
    List {
        /// Only this seat's
        seat: Option<String>,
    },
    /// Remove a schedule
    Rm {
        /// The schedule's id, such as s3
        id: String,
    },
    /// Pause a schedule, or every schedule of a seat: nothing fires and the seat is not started
    Pause {
        /// A schedule's id, or a seat's name
        #[arg(value_name = "ID|SEAT")]
        target: String,
    },
    /// Resume a schedule, or every schedule of a seat; print what fired late
    Resume {
        /// A schedule's id, or a seat's name
        #[arg(value_name = "ID|SEAT")]
        target: String,
    },
}

#[derive(Args, Debug)]
#[command(group = clap::ArgGroup::new("when").required(true).multiple(false))]
struct ScheduleAddArgs {
    /// [SEAT] TEXT: a person names the seat, a seat leaves it out; quote TEXT
    #[arg(value_name = "[SEAT] TEXT", num_args = 1..=2, required = true)]
    words: Vec<String>,
    /// Who gets the answer or message: @login for a person, or an agent's id [default: you, if you are a person]
    ///
    /// For a listed person, the seat must be their assistant and be in their reach list.
    /// A seat can name itself to wake without sending its answer to anyone.
    #[arg(long = "for", value_name = "WHO")]
    for_: Option<String>,
    /// Send TEXT to WHO from the seat, without waking the seat; not for the seat itself
    #[arg(long)]
    say: bool,
    /// Run CMD in the seat's box first; exit 0 with no stdout skips this occasion, otherwise include the output
    ///
    /// Boxed checks use the seat's configured environment and offline setting, without a harness login.
    /// A boxed check can use atm me and atm list (local entries only), plus atm usage if the seat has manage enabled.
    /// The daemon refuses all other ATM requests from a boxed check.
    #[arg(long, value_name = "CMD")]
    check: Option<String>,
    /// Once, at "2026-12-04 19:00", "2026-12-04T19:00", "19:00" (today) or an RFC 3339 time
    #[arg(long, value_name = "TIME", group = "when")]
    at: Option<String>,
    /// Once, after 90s, 20m, 2h, 1d or 1h30m
    #[arg(long = "in", value_name = "DURATION", group = "when")]
    in_: Option<String>,
    /// Repeating, this far apart (at least a minute), counted from now
    #[arg(long, value_name = "DURATION", group = "when")]
    every: Option<String>,
    /// Repeating, by a five-field cron expression such as "0 7 * * *" (numbers only)
    #[arg(long, value_name = "EXPR", group = "when")]
    cron: Option<String>,
    /// The time zone --at and --cron are read in, such as Europe/London
    ///
    /// Defaults to the listed recipient's saved time zone if set, otherwise to atmd's machine time zone.
    #[arg(long, value_name = "ZONE")]
    tz: Option<String>,
}

#[derive(Subcommand, Debug)]
enum ChatPart {
    /// Every running agent with its status; selecting one sets the window's focus
    Agents,
    /// Your conversation with one agent, and an input
    Talk {
        /// Pin the part to this agent [default: follow the window's focus]
        id: Option<String>,
    },
    /// One agent's trace, live for the current turn
    Trace {
        /// Pin the part to this agent [default: follow the window's focus]
        id: Option<String>,
    },
    /// The selected agent's skills and access
    Profile,
    /// Start a quick chat with the message box open
    New,
    /// Print the agent selected in this tmux window, for a pane of your own to follow; with ID, select it
    Focus {
        /// Select this agent in the window
        #[arg(conflicts_with_all = ["follow", "json"])]
        id: Option<String>,
        /// Print again each time another agent is selected, until interrupted
        #[arg(long)]
        follow: bool,
        /// Print the agent's id, folder, harness, model and status as one JSON object (format not yet stable)
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    NameSeat { result: PathBuf },
    #[command(hide = true)]
    Choose { file: PathBuf },
    /// NAME: a pane of your own, the program atm-chat-NAME from PATH
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Subcommand, Debug)]
enum SeatCommand {
    /// Create a seat
    New(SeatNewArgs),
    /// Change a seat's fields; the ones not given are kept
    Update(SeatUpdateArgs),
    /// Print a seat's summary, state, section name, defaults, voice, skills, MCPs, soul status and responsibilities
    Show {
        /// The seat's name
        name: SeatName,
        /// Print the seat view as one JSON object on one line; new fields may be added, so ignore unknown fields
        #[arg(long)]
        json: bool,
    },
    /// Print the skills, MCPs, models and efforts available to a seat
    Choices {
        /// The seat's name
        name: SeatName,
        /// Print the choices as one JSON object on one line; new fields may be added, so ignore unknown fields
        #[arg(long)]
        json: bool,
    },
    /// Print every seat, running or not
    List,
    /// Remove a seat that is not running; its message history stays
    Rm {
        /// The seat's name
        name: SeatName,
    },
}

/// The fields `atm seat new` and `atm seat update` share.
#[derive(Args, Debug)]
struct SeatFields {
    /// The seat's name
    name: SeatName,
    /// One line saying what the seat does
    #[arg(long, value_name = "TEXT")]
    summary: Option<String>,
    /// Agent this seat reports to (on new, defaults to an agent caller)
    #[arg(long, value_name = "NAME")]
    lead: Option<AgentId>,
    /// Voice for spoken replies
    #[arg(long, value_name = "NAME", value_parser = parse_voice)]
    voice: Option<ValidId>,
    /// What the seat owns, in plain prose
    #[arg(long, value_name = "TEXT", conflicts_with = "responsibilities_file")]
    responsibilities: Option<String>,
    /// Read the responsibilities from this file
    #[arg(long, value_name = "PATH")]
    responsibilities_file: Option<PathBuf>,
    /// Read the seat's soul from this file; an empty file clears it at the next start
    #[arg(long, value_name = "PATH")]
    soul_file: Option<PathBuf>,
    /// The seat's harness: claude, pi, codex, agy or freehand
    #[arg(long)]
    harness: Option<String>,
    /// The seat's model on that harness
    #[arg(long)]
    model: Option<String>,
    /// The seat's reasoning effort on that harness
    #[arg(long)]
    effort: Option<String>,
    /// The folder the seat runs in
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Allowed login folder for this harness, in order; repeat for more
    #[arg(long = "login", value_name = "DIR")]
    logins: Vec<PathBuf>,
    /// Add a read-only folder at the seat's next start; repeat for more
    #[arg(long, value_name = "PATH")]
    ro: Vec<PathBuf>,
    /// Add a writable folder at the seat's next start; repeat for more
    #[arg(long, value_name = "PATH")]
    rw: Vec<PathBuf>,
    /// A shared skill for the seat; repeat for more
    #[arg(long = "skill", value_name = "SKILL")]
    skills: Vec<ValidId>,
    /// A shared MCP server for the seat; repeat for more
    #[arg(long = "mcp", value_name = "MCP")]
    mcps: Vec<ValidId>,
}

#[derive(Args, Debug)]
struct SeatNewArgs {
    #[command(flatten)]
    fields: SeatFields,
    /// The seat may start and manage agents and seats
    #[arg(long)]
    manage: bool,
    /// Agent definition file supplying the seat's harness, model, effort, dir, manage and [sandbox] defaults
    #[arg(short = 'f', long, value_name = "FILE")]
    file: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct SeatUpdateArgs {
    /// Drop an existing path as listed in `seat show` before adding grants; repeat for more
    #[arg(long, value_name = "PATH")]
    drop: Vec<PathBuf>,
    /// Remove the seat's login list
    #[arg(long, conflicts_with = "logins")]
    clear_logins: bool,
    /// Remove the seat's lead
    #[arg(long, conflicts_with = "lead")]
    no_lead: bool,
    /// Remove the seat's voice
    #[arg(long, conflicts_with = "voice")]
    no_voice: bool,
    /// Name the seat's chat section (one line, up to 40 characters; empty clears it)
    #[arg(long, value_name = "TEXT")]
    section: Option<String>,
    /// Remove the seat's custom section name
    #[arg(long, conflicts_with = "section")]
    no_section: bool,
    #[command(flatten)]
    fields: SeatFields,
    /// The seat may start and manage agents and seats
    #[arg(long, conflicts_with = "no_manage")]
    manage: bool,
    /// The seat may not manage agents or seats
    #[arg(long)]
    no_manage: bool,
}

#[derive(Args, Debug)]
struct StartArgs {
    /// The agent's id [default: <harness>-<n>]
    id: Option<String>,
    /// Agent definition file (TOML, or +++ TOML frontmatter +++)
    #[arg(short = 'f', long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// claude, pi, codex, agy or freehand [default: claude]
    #[arg(long)]
    harness: Option<String>,
    /// Model passed to the harness [default: the seat's, else the harness's own]
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort passed to the harness [default: the seat's, else the harness's own]
    #[arg(long)]
    effort: Option<String>,
    /// Run this seat: its name is the id, and its seat.toml fills what is not given here or in -f
    #[arg(long)]
    seat: Option<String>,
    /// Folder the agent runs in [default: the seat's, else the current folder]
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Allowed login folder, in preference order; repeat for more
    #[arg(long = "login", value_name = "DIR", conflicts_with = "auth_dir")]
    logins: Vec<PathBuf>,
    /// Harness login folder [default: the harness's own]
    #[arg(long, value_name = "DIR")]
    auth_dir: Option<PathBuf>,
    /// Command put in front of the harness. Takes every word up to `--`, so it must be the last option
    #[arg(long, num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
    wrapper: Vec<String>,
    /// Extra harness arguments (person callers only)
    #[arg(last = true, value_name = "ARGS")]
    args: Vec<String>,
}

#[derive(Args, Debug)]
struct SendArgs {
    /// An agent's id, or @login for a person. Not with --reply-to or --edits
    #[arg(required_unless_present_any = ["reply_to", "edits"])]
    to: Option<String>,
    /// Answer or follow up the message with this id; it goes to the other side of that message
    #[arg(long, value_name = "ID")]
    reply_to: Option<String>,
    /// Replace one of your messages that has not reached its agent yet
    #[arg(long, value_name = "ID", conflicts_with_all = ["reply_to", "as_", "blocker", "wait"])]
    edits: Option<String>,
    /// Relay a listed person's message (the owner, or a channel for the people on its people line)
    #[arg(long = "as", value_name = "@NAME")]
    as_: Option<String>,
    /// Original send time in milliseconds since the Unix epoch (person callers only)
    #[arg(long, value_name = "EPOCH_MS")]
    sent_at: Option<u64>,
    /// Slip it into the recipient's turn, and wait for the answer
    #[arg(long)]
    blocker: bool,
    /// With --blocker: slip it in, but do not wait; the answer comes like any message
    #[arg(long, requires = "blocker", conflicts_with = "wait")]
    no_wait: bool,
    /// Wait for the answer and print it
    #[arg(long)]
    wait: bool,
    /// Deliver with the recipient's next turn, without waking it or asking for a reply
    #[arg(long)]
    fyi: bool,
    /// Attach a local file; repeat for more files.
    ///
    /// PNG, JPEG, GIF and WebP extensions select the picture path; without an extension, use the content signature.
    /// Other files are plain attachments. Pictures are limited to 10 MiB each and 20 MiB together.
    #[arg(long, value_name = "PATH", conflicts_with = "edits")]
    attach: Vec<PathBuf>,
    /// Always attach as a plain file, regardless of extension or content; repeat for more files. No picture size limits
    #[arg(long, value_name = "PATH", conflicts_with = "edits")]
    attach_file: Vec<PathBuf>,
    /// The message: words joined by spaces, or with --reply-to/--edits one quoted argument [default: stdin]
    #[arg(value_name = "TEXT")]
    text: Vec<String>,
}

#[derive(Args, Debug)]
struct TraceArgs {
    /// The agent's id
    id: String,
    /// How many of the latest turns to print [default: 1]
    #[arg(long, value_name = "N", default_value_t = 1)]
    turns: usize,
    /// Keep printing the steps as they happen, until interrupted
    #[arg(long, conflicts_with = "before")]
    follow: bool,
    /// Only turns before this one: read further back
    #[arg(long, value_name = "TURN")]
    before: Option<u64>,
    /// Print what step N, a tool's result, returned, instead of turns
    #[arg(long, value_name = "N", conflicts_with_all = ["turns", "follow", "before"])]
    step: Option<u64>,
    /// Print each line as one JSON object instead (format not yet stable)
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_precedence_over_arg = true
)]
struct HistoryArgs {
    #[command(subcommand)]
    part: Option<HistoryPart>,
    /// One address: your conversation with it. Two: their conversation with each other
    #[arg(num_args = 0..=2, value_name = "ADDRESS")]
    with: Vec<String>,
    /// How many of the latest messages to print [default: 50]
    #[arg(long, value_name = "N")]
    last: Option<usize>,
    /// Print every message stored after this one instead: where a program that reads history picks up again
    #[arg(long, value_name = "ID", conflicts_with = "last")]
    after: Option<atm_core::id::MessageId>,
    /// Keep printing new messages as they arrive, until interrupted
    #[arg(long)]
    follow: bool,
    /// Print each message as one JSON object per line (a stable format: connector contract 1)
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand, Debug)]
enum HistoryPart {
    /// Read a file named by a stored message
    #[command(
        after_help = "Exit 3: not on that message's [file] line.\nExit 4: outside the sender's folders."
    )]
    File {
        #[arg(value_name = "MSG")]
        id: atm_core::id::MessageId,
        /// The path exactly as shown on the line, or with ~/ spelled out
        #[arg(value_name = "PATH")]
        path: String,
        /// Save raw bytes to FILE instead of stdout
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
}

impl Cli {
    /// Parses `argv`. clap gives `--wrapper` every word, `--` included, so the words after the first `--` are
    /// moved to the harness arguments here.
    fn parse_args<I, T>(argv: I) -> Result<Cli, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let mut cli = Cli::try_parse_from(argv)?;
        if let Command::Start(s) = &mut cli.command {
            if let Some(at) = s.wrapper.iter().position(|w| w == "--") {
                if at == 0 {
                    return Err(Cli::command().error(
                        ClapErrorKind::InvalidValue,
                        "--wrapper needs a command before `--`",
                    ));
                }
                s.args = s.wrapper.split_off(at + 1);
                s.wrapper.pop();
            }
        }
        Ok(cli)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse_args(std::env::args_os()).unwrap_or_else(|e| e.exit());
    let paths = Paths::resolve(
        std::env::var_os("ATM_CORE_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("XDG_CONFIG_HOME"),
    );
    let stdout = io::stdout();
    let tty = stdout.is_terminal();
    match run(cli.command, &paths, &mut stdout.lock(), tty) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("atm: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Runs one command, printing its lines to `out` as they come, and returns how to exit, or the failure message.
/// `tty`: `out` is a terminal, so message text is shown with its control characters escaped.
fn run(
    command: Command,
    paths: &Paths,
    out: &mut impl Write,
    tty: bool,
) -> Result<ExitCode, String> {
    match command {
        Command::Start(s) => {
            let file = load_agent_file(s.file.as_deref())?;
            let cwd =
                std::env::current_dir().map_err(|e| format!("cannot read current folder: {e}"))?;
            let params = merge_start_params(
                file,
                StartOverrides {
                    id: s.id,
                    harness: s.harness,
                    model: s.model,
                    effort: s.effort,
                    dir: s.dir,
                    auth_dir: s.auth_dir,
                    logins: s.logins,
                    wrapper: s.wrapper,
                    args: s.args,
                    seat: s.seat,
                },
                &cwd,
            )?;
            let r: StartResult = call(paths, "start", &params, START_WAIT)?;
            if r.unboxed {
                eprintln!("UNBOXED (sandbox = none): using the owner's harness setup; no login selection, rollover, or seat skill/MCP injection");
            }
            say(out, format!("{} started (pid {})", r.id, r.pid))?;
        }
        Command::Stop { id } => {
            let r: StopResult = call(paths, "stop", &StopParams { id }, STOP_WAIT)?;
            say(
                out,
                if r.was_running {
                    format!("{} stopped", r.id)
                } else {
                    format!("{} was not running; entry removed", r.id)
                },
            )?;
            if let Some(schedules) = &r.schedules {
                say(out, stop_schedules_line(&r.id, schedules, now_ms()))?;
            }
        }
        Command::Restart { id } => {
            let r: RestartResult = call(paths, "restart", &RestartParams { id }, FIRST_LINE_WAIT)?;
            say(out, format!("restart requested for {}", r.id))?;
        }
        Command::Send(s) => {
            let (to, text) = if s.edits.is_some() {
                (
                    None,
                    unaddressed_words(s.to, s.text).map_err(|_| {
                        "--edits takes no NAME: put the replacement text in quotes".to_owned()
                    })?,
                )
            } else {
                addressed(s.to, s.reply_to.as_deref(), s.text)?
            };
            let mut params = SendParams {
                as_: s.as_,
                sent_at: s.sent_at,
                to,
                reply_to: s.reply_to,
                edits: s.edits,
                body: body(text, io::stdin().lock())?,
                blocker: s.blocker,
                // A blocker's sender waits unless told not to; `wait` alone says so on the wire.
                wait: s.wait || (s.blocker && !s.no_wait),
                fyi: s.fyi,
                images: Vec::new(),
                files: Vec::new(),
            };
            if let Some(why) = params.fyi_conflict() {
                return Err(why.to_owned());
            }
            add_attachments(&mut params, s.attach, s.attach_file)?;
            // An old daemon must refuse, not silently drop files, wake the seat or use the owner's login.
            let method = if !params.files.is_empty() {
                "send.attach"
            } else if params.fyi {
                "send.fyi"
            } else if params.as_.is_some() {
                "send.as"
            } else {
                "send"
            };
            let mut lines = open(paths, method, &params, FIRST_LINE_WAIT)?;
            let sent: Sent = if params.files.is_empty() {
                next(&mut lines, Some(FIRST_LINE_WAIT))?
            } else {
                match lines.next(None) {
                    Err(client::CallError::Daemon(error)) if error.code == code::UNKNOWN_METHOD => {
                        return Err(
                            "this atmd does not support file attachments; update atmd".into()
                        );
                    }
                    Err(error) => return Err(error.to_string()),
                    Ok(None) => return Err("atmd closed without answering".into()),
                    Ok(Some(result)) => {
                        serde_json::from_value(result).map_err(|e| e.to_string())?
                    }
                }
            };
            if let Some(why) = &sent.queued {
                say(
                    out,
                    format!(
                        "{} queued for {}: {}",
                        sent.id,
                        sent.to,
                        line_shown(why, tty)
                    ),
                )?;
            } else {
                say(out, format!("{} sent to {}", sent.id, sent.to))?;
            }
            if sent.waiting {
                // atmd ends the wait: after its limit for an agent, never for a person.
                let answer: Answer = next(&mut lines, None)?;
                return answered(out, &sent, answer.reply, tty);
            }
        }
        Command::Person(part) => match part {
            PersonCommand::Add {
                name,
                reach,
                tz,
                assistant,
            } => {
                let entry: PersonEntry = call(
                    paths,
                    "person.add",
                    &PersonEntry {
                        name,
                        reach,
                        tz,
                        assistant,
                    },
                    FIRST_LINE_WAIT,
                )?;
                say(out, person_line(entry))?;
            }
            PersonCommand::Assistant { name, agent, .. } => {
                let entry: PersonEntry = call(
                    paths,
                    "person.assistant",
                    &PersonAssistantParams {
                        name,
                        assistant: agent,
                    },
                    FIRST_LINE_WAIT,
                )?;
                say(out, person_line(entry))?;
            }
            PersonCommand::Tz { name, zone, .. } => {
                let entry: PersonEntry = call(
                    paths,
                    "person.tz",
                    &PersonTzParams { name, tz: zone },
                    FIRST_LINE_WAIT,
                )?;
                say(out, person_line(entry))?;
            }
            PersonCommand::Remove { name } => {
                let params = PersonRemoveParams { name };
                let _: () = call(paths, "person.remove", &params, FIRST_LINE_WAIT)?;
                say(out, format!("@{} removed", params.name))?;
            }
            PersonCommand::List => {
                let entries: Vec<PersonListEntry> =
                    call(paths, "person.list", &(), FIRST_LINE_WAIT)?;
                for entry in entries {
                    say(out, person_line(entry))?;
                }
            }
        },
        Command::Quiet { duration } => {
            let for_ms = quiet_for(&duration)?;
            let _: QuietResult = call(paths, "quiet", &QuietParams { for_ms }, FIRST_LINE_WAIT)?;
            match for_ms {
                Some(_) => say(
                    out,
                    format!("quiet for {duration}, or until this turn ends"),
                )?,
                None => say(out, "quiet is off")?,
            }
        }
        Command::History(h) => {
            if let Some(HistoryPart::File {
                id,
                path,
                out: dest,
            }) = h.part
            {
                return history_file(paths, HistoryFileParams { id, path }, dest.as_deref(), out);
            }
            let params = HistoryParams {
                with: h.with,
                last: h.last,
                after: h.after,
                follow: h.follow,
            };
            let mut lines = open(paths, "history", &params, FIRST_LINE_WAIT)?;
            // An empty thread has no initial line. Follow it until its first message arrives.
            let wait = (!h.follow).then_some(FIRST_LINE_WAIT);
            while let HistoryLine::Message(m) = next(&mut lines, wait)? {
                if h.json {
                    say(out, json_line(&HistoryJsonLine { v: 1, message: &m })?)?;
                } else {
                    say(out, entry(&m, tty))?;
                }
            }
        }
        Command::List { all, json } => {
            let status: StatusLine = match client::call(
                &paths.socket(),
                "status",
                serde_json::json!({"follow": false}),
                FIRST_LINE_WAIT,
            ) {
                Ok(value) => serde_json::from_value(value)
                    .map_err(|e| format!("unexpected reply from atmd: {e}"))?,
                Err(client::CallError::Daemon(error))
                    if error.code == atm_protocol::code::CHECK_STATUS_REFUSED =>
                {
                    let entries = list(paths, all)?;
                    if json {
                        for entry in &entries {
                            say(out, json_line(entry)?)?;
                        }
                    } else if !entries.is_empty() {
                        say(out, list_lines(&entries, tty))?;
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                Err(error) => return Err(error.to_string()),
            };
            let stopped: Vec<ListEntry> = if all {
                list(paths, true)?
                    .into_iter()
                    .filter(|e| !e.running)
                    .collect()
            } else {
                Vec::new()
            };
            if status.unboxed {
                if json {
                    eprintln!("UNBOXED (sandbox = none)");
                } else {
                    say(out, "UNBOXED (sandbox = none)")?;
                }
            }
            if json {
                for agent in &status.agents {
                    say(out, json_line(agent)?)?;
                }
                for e in &stopped {
                    let seat = serde_json::json!({
                        "id": e.id, "running": false, "seat": e.seat, "summary": e.summary,
                    });
                    say(out, json_line(&seat)?)?;
                }
            } else {
                let rows = agent_rows(&status.agents, &stopped, now_ms(), tty);
                if !rows.is_empty() {
                    say(out, rows)?;
                }
            }
            // After this daemon's own rows, which are as they always were: the paired daemons'. The rows are
            // out before they are asked, so a peer that is slow to answer never holds the local list back.
            out.flush().map_err(|e| format!("cannot print: {e}"))?;
            let peers = peer_list(paths);
            for line in federation_lines(&peers) {
                if json {
                    eprintln!("{line}");
                } else {
                    say(out, line)?;
                }
            }
            if json {
                for line in peer_json(&peers) {
                    say(out, json_line(&line)?)?;
                }
            } else {
                let zone = jiff::tz::TimeZone::system();
                for line in peer_lines(&peers, &zone, tty) {
                    say(out, line)?;
                }
            }
        }
        Command::Usage { json } => {
            let rows: Vec<UsageRow> = call(paths, "usage", &(), FIRST_LINE_WAIT)?;
            if json {
                for row in rows {
                    say(out, json_line(&row)?)?;
                }
            } else {
                print_usage(out, &rows)?;
            }
        }
        Command::Health => {
            let report: HealthReport = call(paths, "health", &(), FIRST_LINE_WAIT)?;
            say(out, format!("Messaging health ({})", report.zone))?;
            say(
                out,
                "Date        Double answers  Held deliveries  Unnoticed stops",
            )?;
            for day in report.days {
                say(
                    out,
                    format!(
                        "{:<10}  {:>14}  {:>15}  {:>15}",
                        day.date, day.double_answers, day.held_deliveries, day.unnoticed_stops
                    ),
                )?;
            }
            say(
                out,
                "Silent hangs with no pending delivery are not counted.",
            )?;
        }
        Command::Trace(t) => {
            if let Some(step) = t.step {
                let params = StepBodyParams {
                    id: t.id,
                    step,
                    run: None,
                };
                let body: StepBody = call(paths, "trace.step", &params, FIRST_LINE_WAIT)?;
                if t.json {
                    say(out, json_line(&body)?)?;
                } else {
                    // A tool's output: on a terminal, its control characters are shown, never acted on.
                    say(out, shown(body.body.trim_end_matches('\n'), tty))?;
                    if body.truncated {
                        say(out, "(cut short: atmd sends at most 64 KiB of a result)")?;
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            let id = t.id.clone();
            let params = TraceParams {
                id: t.id,
                follow: t.follow,
                turns: t.turns,
                before: t.before,
                run: None,
            };
            let json = t.json;
            let mut lines = open(paths, "trace", &params, FIRST_LINE_WAIT)?;
            // Plain text waits for the backlog, so that only its end is printed.
            let mut backlog = Vec::new();
            let mut wait = Some(FIRST_LINE_WAIT);
            loop {
                let line: TraceLine = next(&mut lines, wait)?;
                if json {
                    say(out, json_line(&line)?)?;
                }
                match line {
                    TraceLine::End(_) => break,
                    // From here on the steps come as they happen.
                    TraceLine::Live(_) => {
                        say_backlog(out, &id, &mut backlog, tty)?;
                        wait = None;
                    }
                    _ if json => (),
                    line if wait.is_none() => {
                        if let Some(text) = trace_text(&id, &line) {
                            say(out, cut_line(&text, tty))?;
                        }
                    }
                    line => backlog.push(line),
                }
            }
            say_backlog(out, &id, &mut backlog, tty)?;
        }
        Command::Interrupt { id } => {
            let r: Interrupted = call(paths, "interrupt", &InterruptParams { id }, INTERRUPT_WAIT)?;
            let mut text = match r.held_until {
                Some(until) => format!(
                    "{}'s turn {} was interrupted; what waits for it is held for you until {}, or until you write to it",
                    r.id,
                    r.turn,
                    chat::clock(until)
                ),
                None => format!("{}'s turn {} was interrupted", r.id, r.turn),
            };
            if r.kept > 0 {
                text += &format!(
                    "; but {} would not give back {}, which it runs next",
                    r.id,
                    chat::messages(r.kept)
                );
            }
            say(out, text)?;
        }
        Command::Seen { with, up_to } => {
            let r: SeenResult = call(
                paths,
                "seen",
                &SeenParams {
                    with: with.clone(),
                    up_to,
                },
                FIRST_LINE_WAIT,
            )?;
            say(out, format!("{} unseen from {with}", r.unseen))?;
        }
        Command::Chat {
            part: Some(ChatPart::NameSeat { result }),
        } => {
            // The private name reader needs just its tty and result file, not a daemon connection.
            return match chat::name_seat(&result) {
                Ok(true) => Ok(ExitCode::SUCCESS),
                Ok(false) => Ok(ExitCode::FAILURE),
                Err(e) => Err(e.to_string()),
            };
        }
        Command::Chat {
            part: Some(ChatPart::Choose { file }),
        } => {
            // The picker's list needs just its tty and the file its rows are in, as the name reader does.
            // It ends well when the list was closed with no pick, too: only a fault is a failure.
            return chat::choose(&file)
                .map(|()| ExitCode::SUCCESS)
                .map_err(|e| e.to_string());
        }
        Command::Chat { part } => {
            // Every public chat command, the owner's own panes included, is for people.
            chat::person_only(&paths.socket())?;
            // For completing the `:` line.
            let commands: Vec<String> = Cli::command()
                .get_subcommands()
                .map(|c| c.get_name().to_owned())
                .collect();
            match part {
                None => chat::layout(paths, commands)?,
                Some(ChatPart::Agents) => chat::part(paths, chat::Kind::Agents, None, commands)?,
                Some(ChatPart::Talk { id }) => chat::part(paths, chat::Kind::Talk, id, commands)?,
                Some(ChatPart::Trace { id }) => chat::part(paths, chat::Kind::Trace, id, commands)?,
                Some(ChatPart::Profile) => chat::part(paths, chat::Kind::Profile, None, commands)?,
                Some(ChatPart::New) => chat::new_chat(paths, commands)?,
                Some(ChatPart::Focus { id, follow, json }) => {
                    chat::focus(paths, id, follow, json, out)?
                }
                Some(ChatPart::Other(args)) => chat::run_named(&args)?,
                Some(ChatPart::NameSeat { .. } | ChatPart::Choose { .. }) => (),
            }
        }
        Command::Web { command } => match command {
            None => atm_cli::web::run(paths)?,
            Some(WebCommand::Pair) => say(out, atm_cli::web::pair(paths)?)?,
            Some(WebCommand::Unpair) => {
                atm_cli::web::unpair(paths)?;
                say(out, "Paired devices forgotten")?;
            }
        },
        Command::Status { json, follow } => {
            let mut lines = open(paths, "status", &StatusParams { follow }, FIRST_LINE_WAIT)?;
            let mut wait = Some(FIRST_LINE_WAIT);
            loop {
                let line: StatusLine = next(&mut lines, wait)?;
                if json {
                    say(out, json_line(&line)?)?;
                } else {
                    say(out, chat::status_line(&line))?;
                }
                if !follow {
                    break;
                }
                wait = None;
            }
        }
        Command::Me => {
            let me: MeResult = call(paths, "me", &serde_json::json!({}), FIRST_LINE_WAIT)?;
            say(out, me_lines(&me, tty))?;
        }
        Command::Update { commit, notify } => {
            let params = UpdateInstallParams {
                commit,
                notify,
                // A command names its commit itself: main's head or any commit before it.
                head: false,
            };
            let r: UpdateStarted = call(paths, "update.install", &params, FIRST_LINE_WAIT)?;
            say(
                out,
                format!(
                    "updating to {}\nlog: {}\nThe result arrives as a message. \
                     Only channels with a build setting are rebuilt.",
                    r.commit, r.log
                ),
            )?;
        }
        Command::Version => {
            say(out, format!("atm {}", version_line()))?;
            // The two differ between an install and the restart that follows it.
            let d: VersionResult = call(paths, "version", &serde_json::json!({}), FIRST_LINE_WAIT)?;
            let running = atm_core::build::describe(&d.version, d.commit.as_deref());
            say(out, format!("atmd {running}"))?;
        }
        Command::Seat(SeatCommand::New(s)) => {
            let file = load_agent_file(s.file.as_deref())?;
            let cwd =
                std::env::current_dir().map_err(|e| format!("cannot read current folder: {e}"))?;
            let params = seat_new_params(s, file, &cwd)?;
            let _: serde_json::Value = call(paths, "seat.new", &params, FIRST_LINE_WAIT)?;
            // atmd's reply is not read: the folder is where this side's `Paths` put it.
            let folder = paths.seat(&params.name);
            say(
                out,
                format!("seat {} created at {}", params.name, folder.display()),
            )?;
        }
        Command::Seat(SeatCommand::Update(s)) => {
            let cwd =
                std::env::current_dir().map_err(|e| format!("cannot read current folder: {e}"))?;
            let params = seat_update_params(s, &cwd)?;
            let view: SeatView = call(paths, "seat.update", &params, FIRST_LINE_WAIT)?;
            say(out, format!("seat {} updated", params.name))?;
            if view.running
                && !(params.ro_add.is_empty() && params.rw_add.is_empty() && params.drop.is_empty())
            {
                say(
                    out,
                    format!(
                        "{} is running; the folder change takes effect at its next start",
                        params.name
                    ),
                )?;
            }
        }
        Command::Seat(SeatCommand::Show { name, json }) => {
            let params = SeatShowParams { name };
            if json {
                // Keep the whole daemon view, including fields a newer daemon may add.
                let view: serde_json::Value = call(paths, "seat.show", &params, FIRST_LINE_WAIT)?;
                say(out, json_line(&view)?)?;
            } else {
                let view: SeatView = call(paths, "seat.show", &params, FIRST_LINE_WAIT)?;
                say(out, seat_lines(&view, tty))?;
            }
        }
        Command::Seat(SeatCommand::Choices { name, json }) => {
            let params = SeatChoicesParams { name };
            if json {
                // Keep the whole daemon reply, including fields a newer daemon may add.
                let reply: serde_json::Value =
                    call(paths, "seat.choices", &params, FIRST_LINE_WAIT)?;
                say(out, json_line(&reply)?)?;
            } else {
                let choices: SeatChoicesResult =
                    call(paths, "seat.choices", &params, FIRST_LINE_WAIT)?;
                if !choices.rows.is_empty() {
                    say(out, seat_choices_lines(&choices.rows, tty))?;
                }
            }
        }
        Command::Seat(SeatCommand::List) => {
            let seats: Vec<ListEntry> = list(paths, true)?.into_iter().filter(|e| e.seat).collect();
            if !seats.is_empty() {
                say(out, list_lines(&seats, tty))?;
            }
        }
        Command::Schedule(command) => schedule(paths, command, out, tty)?,
        Command::Channel(command) => channel(paths, command, out)?,
        Command::Peer(command) => {
            let (name, off) = match command {
                PeerCommand::Off { name } => (name, true),
                PeerCommand::On { name } => (name, false),
            };
            let method = if off { "peer.off" } else { "peer.on" };
            let mut reply = open(
                paths,
                method,
                &PeerSwitchParams { name: name.clone() },
                FIRST_LINE_WAIT,
            )?;
            let result: PeerSwitchResult = next(&mut reply, None)?;
            let mut line = if result.off {
                format!("{name} is off: nothing more crosses until `atm peer on {name}`; already committed traffic cannot be recalled")
            } else {
                format!("{name} is on")
            };
            if !result.waits_ended {
                line.push_str("; some waits not ended");
            }
            if !result.durable {
                line.push_str("; switch durability across restart is uncertain");
            }
            say(out, line)?;
        }
        Command::Seat(SeatCommand::Rm { name }) => {
            let r: SeatRmResult = call(paths, "seat.rm", &SeatRmParams { name }, FIRST_LINE_WAIT)?;
            if r.removed {
                say(out, format!("seat {} removed", r.name))?;
            } else {
                say(out, format!("no seat {} to remove", r.name))?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn channel(paths: &Paths, command: ChannelCommand, out: &mut impl Write) -> Result<(), String> {
    match command {
        ChannelCommand::List => {
            let entries: Vec<ChannelEntry> = call(paths, "channel.list", &(), FIRST_LINE_WAIT)?;
            for entry in &entries {
                say(out, channel_line(entry))?;
            }
        }
        ChannelCommand::Show { name } => {
            let view: ChannelView = call(
                paths,
                "channel.show",
                &ChannelParams { name },
                FIRST_LINE_WAIT,
            )?;
            say(
                out,
                format!("{}: {}", view.entry.name, channel_state(&view.entry.state)),
            )?;
            let command = std::iter::once(view.command.to_string_lossy().as_ref())
                .chain(view.args.iter().map(String::as_str))
                .map(|word| format!("{word:?}"))
                .collect::<Vec<_>>()
                .join(" ");
            say(out, format!("command: {command}"))?;
            say(out, format!("acts as: {}", channel_acts_as(&view)))?;
            say(
                out,
                format!("log: {}", channel_log_line(&view.log.to_string_lossy())),
            )?;
            if !view.tail.is_empty() {
                say(out, "last log lines:")?;
                for line in &view.tail {
                    say(out, channel_log_line(line))?;
                }
            }
        }
        ChannelCommand::Start { name } => channel_change(paths, "channel.start", name, out)?,
        ChannelCommand::Stop { name } => channel_change(paths, "channel.stop", name, out)?,
    }
    Ok(())
}

fn channel_change(
    paths: &Paths,
    method: &str,
    name: ValidId,
    out: &mut impl Write,
) -> Result<(), String> {
    let entry: ChannelEntry = call(paths, method, &ChannelParams { name }, STOP_WAIT)?;
    say(out, channel_line(&entry))
}

/// Whose messages a channel may send, and whether it has the owner's other powers.
fn channel_acts_as(view: &ChannelView) -> String {
    if view.scope.is_some() {
        let mut who = "speaks for the owner (restricted)".to_owned();
        for name in view.people.iter().flatten() {
            who.push_str(&format!(", @{name}"));
        }
        return who;
    }
    match view.people.as_deref() {
        None => "the owner (no people line: it can do all the owner can)".into(),
        Some([]) => "nobody (an empty people line)".into(),
        Some(people) => people
            .iter()
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn channel_state(state: &ChannelState) -> String {
    match state {
        ChannelState::Running => "running".into(),
        ChannelState::Restarting { seconds } => format!("restarting in {seconds}s"),
        ChannelState::Stopping => "stopping".into(),
        ChannelState::Stopped => "stopped".into(),
    }
}

fn channel_line(entry: &ChannelEntry) -> String {
    let mut line = format!("{}: {}", entry.name, channel_state(&entry.state));
    if let Some(last) = &entry.last_line {
        line.push_str(" — ");
        line.push_str(&channel_log_line(last));
    }
    line
}

fn channel_log_line(line: &str) -> String {
    // A bridge's output can contain arbitrary chat text. Don't replay terminal control sequences.
    let mut safe = String::new();
    for c in line.chars() {
        if c.is_control() && c != '\t' {
            safe.extend(c.escape_default());
        } else {
            safe.push(c);
        }
    }
    safe
}

fn schedule(
    paths: &Paths,
    command: ScheduleCommand,
    out: &mut impl Write,
    tty: bool,
) -> Result<(), String> {
    let now = now_ms();
    match command {
        ScheduleCommand::Add(a) => {
            let params = schedule_add_params(a)?;
            let view: ScheduleView = call(paths, "schedule.add", &params, FIRST_LINE_WAIT)?;
            say(out, schedule_line(&view, now, tty))?;
        }
        ScheduleCommand::List { seat } => {
            let list: ScheduleList = call(
                paths,
                "schedule.list",
                &ScheduleListParams { seat },
                FIRST_LINE_WAIT,
            )?;
            for view in &list.schedules {
                say(out, schedule_line(view, now, tty))?;
            }
        }
        ScheduleCommand::Rm { id } => {
            let view: ScheduleView = call(
                paths,
                "schedule.rm",
                &ScheduleRmParams { id },
                FIRST_LINE_WAIT,
            )?;
            say(out, format!("removed {}", schedule_line(&view, now, tty)))?;
        }
        ScheduleCommand::Pause { target } => {
            let r: Paused = call(
                paths,
                "schedule.pause",
                &ScheduleTargetParams { target },
                FIRST_LINE_WAIT,
            )?;
            say(out, format!("paused {}", r.paused.join(", ")))?;
        }
        ScheduleCommand::Resume { target } => {
            let r: Resumed = call(
                paths,
                "schedule.resume",
                &ScheduleTargetParams { target },
                FIRST_LINE_WAIT,
            )?;
            say(out, resumed_lines(&r))?;
        }
    }
    Ok(())
}

/// `schedule.add`'s parameters: `[SEAT] TEXT`, and the one form of when that clap let through.
fn schedule_add_params(a: ScheduleAddArgs) -> Result<ScheduleAddParams, String> {
    let mut words = a.words.into_iter();
    let (seat, text) = match (words.next(), words.next()) {
        (Some(text), None) => (None, text),
        (Some(seat), Some(text)) => (Some(seat), text),
        _ => return Err("give the text the seat is to act on".into()),
    };
    let when = match (a.at, a.in_, a.every, a.cron) {
        (Some(at), ..) => WhenText::At(at),
        (_, Some(span), ..) => WhenText::In(span),
        (_, _, Some(span), _) => WhenText::Every(span),
        (.., Some(cron)) => WhenText::Cron(cron),
        _ => return Err("say when: --at, --in, --every or --cron".into()),
    };
    Ok(ScheduleAddParams {
        seat,
        for_: a.for_,
        when,
        tz: a.tz,
        text,
        check: a.check,
        say: a.say,
    })
}

fn zone(name: &str) -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get(name).unwrap_or(jiff::tz::TimeZone::UTC)
}

/// One schedule on one line: `s3  assistant  for @ada  every day 07:00 (Europe/London)  next 4 Dec 07:00  last
/// 3 Dec 07:00 ok  "text"`.
fn schedule_line(v: &ScheduleView, now: u64, tty: bool) -> String {
    use atm_core::schedule::{moment, span_words};
    let tz = zone(&v.tz);
    let mut parts = vec![
        v.id.clone(),
        v.seat.clone(),
        format!("for {}", v.for_),
        format!("{} ({})", v.words, v.tz),
    ];
    if v.paused {
        parts.push("paused".into());
    }
    let open = v.occurrence.as_ref().filter(|o| o.status.open());
    match v.next {
        Some(next) => parts.push(format!("next {}", moment(next, &tz, now))),
        None if open.is_none() => parts.push("no next".into()),
        None => (),
    }
    if let Some(o) = &v.occurrence {
        let due = moment(o.due, &tz, now);
        let (mut how, late_ms) = match &o.status {
            Status::Checking => (format!("checking {due}"), 0),
            Status::Due { number } => (format!("firing {due}, try {number}"), 0),
            Status::Waiting { attempt }
            | Status::InHand { attempt, .. }
            | Status::ToRetry { attempt, .. } => {
                (format!("firing {due}, try {}", attempt.number), 0)
            }
            Status::Done { late_ms } => (format!("last {due} ok"), *late_ms),
            Status::Quiet => (format!("last {due} quiet"), 0),
            Status::Failed { why, late_ms } => (format!("last {due} failed ({why})"), *late_ms),
            Status::Stopped { late_ms } => (format!("last {due} stopped"), *late_ms),
            Status::Interrupted { late_ms } => (format!("last {due} interrupted"), *late_ms),
        };
        if late_ms >= 60_000 {
            let late = span_words(late_ms / 60_000 * 60_000);
            how.push_str(&format!(", {late} late"));
        }
        if let Some(cost) = o.cost.filter(|_| !o.status.open()) {
            how.push_str(&format!(", {}", turn_cost(cost)));
        }
        parts.push(how);
    }
    if let Some(check) = &v.check {
        parts.push(format!("if {}", atm_core::render::check_command(check)));
    }
    let prefix = if v.say { "says " } else { "" };
    parts.push(format!("{prefix}\"{}\"", v.text));
    line_shown(&parts.join("  "), tty).into_owned()
}

/// What `atm schedule resume` prints: what it resumed, and what fires late now.
fn resumed_lines(r: &Resumed) -> String {
    let mut lines = vec![if r.resumed.is_empty() {
        "nothing was paused".to_owned()
    } else {
        format!("resumed {}", r.resumed.join(", "))
    }];
    for id in &r.fired {
        lines.push(format!("{id} was due while paused and fires now, late"));
    }
    lines.join("\n")
}

/// `list`'s entries. A reply with ids but no entries (an atmd from before seats) reads as running throwaways.
fn list(paths: &Paths, all: bool) -> Result<Vec<ListEntry>, String> {
    let r: ListResult = call(paths, "list", &ListParams { all }, FIRST_LINE_WAIT)?;
    if !r.entries.is_empty() {
        return Ok(r.entries);
    }
    Ok(r.ids
        .into_iter()
        .map(|id| ListEntry {
            id,
            running: true,
            seat: false,
            summary: String::new(),
        })
        .collect())
}

/// What the paired daemons said, for `atm list`. A daemon with no federation says nothing, and one from before
/// federation does not know the request: both read as no peers. The daemon's own rows are printed by now, so
/// a failure here is said and is not the command's.
fn peer_list(paths: &Paths) -> PeerListResult {
    let params = serde_json::json!({});
    let asked = match client::call(&paths.socket(), "peer.list", params, FIRST_LINE_WAIT) {
        Ok(value) => serde_json::from_value(value).map_err(|e| e.to_string()),
        Err(client::CallError::Daemon(error))
            if error.code == atm_protocol::code::UNKNOWN_METHOD =>
        {
            Ok(PeerListResult::default())
        }
        Err(error) => Err(error.to_string()),
    };
    asked.unwrap_or_else(|error| {
        eprintln!("atm: the paired daemons were not asked: {error}");
        PeerListResult::default()
    })
}

/// What is wrong with this install's own federation, one line each: the settings ask for it and were
/// refused, or its door is not listening, so that paired daemons cannot ask it until it is.
fn federation_lines(peers: &PeerListResult) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(reason) = &peers.off {
        lines.push(format!("federation: off ({reason})"));
    }
    if let Some(door) = peers.door.as_ref().filter(|door| !door.listening) {
        let reason = door.reason.as_deref().unwrap_or("no reason given");
        lines.push(format!(
            "the peer door is not listening on {}: {reason}",
            door.address
        ));
    }
    lines
}

/// Per paired daemon, in the order of the settings: one row per agent, `<id>@<peer>  running  <summary>`, the
/// names padded to one width over all of them, or one line saying why there are none.
fn peer_lines(peers: &PeerListResult, zone: &jiff::tz::TimeZone, tty: bool) -> Vec<String> {
    let name = |id: &str, peer: &str| format!("{}@{}", line_shown(id, tty), line_shown(peer, tty));
    let width = peers
        .peers
        .iter()
        .flat_map(|peer| {
            match &peer.state {
                PeerState::Answered { agents } => agents.as_slice(),
                _ => &[],
            }
            .iter()
            .map(|agent| name(&agent.id, &peer.name).chars().count())
        })
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for peer in &peers.peers {
        let shown = line_shown(&peer.name, tty);
        let clock = |since| atm_core::render::clock_time(since, zone);
        let status = match &peer.state {
            PeerState::Asking => Some("no answer yet".to_owned()),
            PeerState::Unknown => Some("unknown state (update atm)".to_owned()),
            PeerState::Answered { agents } => {
                for agent in agents {
                    let mut line = format!("{:<width$}  running", name(&agent.id, &peer.name));
                    if !agent.summary.is_empty() {
                        line.push_str("  ");
                        line.push_str(&line_shown(&agent.summary, tty));
                    }
                    lines.push(line);
                }
                None
            }
            PeerState::Unreachable { since } => {
                Some(format!("unreachable since {}", clock(*since)))
            }
            PeerState::Refused { reason, .. } => {
                let reason = reason
                    .as_deref()
                    .unwrap_or("check the key, the names and the address on both sides");
                Some(format!("refused ({})", line_shown(reason, tty)))
            }
            PeerState::Off { reason } => Some(format!("off ({})", line_shown(reason, tty))),
        };
        let detail = if let Some(queue) = &peer.queue {
            let noun = if queue.waiting == 1 {
                "message"
            } else {
                "messages"
            };
            let waiting = format!("{} {noun} waiting", queue.waiting);
            // A switch or login refusal can be newer than the shipper's previous delivery hold.
            // Also keep an unknown state visible rather than replacing it with a hold reason.
            let state_explains = matches!(&peer.state, PeerState::Off { .. } | PeerState::Unknown)
                || matches!(&peer.state, PeerState::Refused { reason: Some(reason), .. }
                    if matches!(reason.as_str(), atm_protocol::PEER_OFF_THERE | atm_protocol::PEER_LOGIN_THERE));
            Some(match queue.held.as_ref().filter(|_| !state_explains) {
                Some(PeerHold::Unreachable { since }) => {
                    format!("unreachable since {}, {waiting}", clock(*since))
                }
                Some(PeerHold::Starting { recipient }) => {
                    format!("{waiting}: {} is being started", line_shown(recipient, tty))
                }
                Some(PeerHold::AtPeer) => format!("{waiting}: delivery is held at the peer"),
                Some(PeerHold::Unsupported) => {
                    format!("{waiting}: it runs an atm that does not take messages yet")
                }
                Some(PeerHold::LocalFailure) => {
                    format!("{waiting}: delivery is held by a local error")
                }
                Some(PeerHold::Unknown) => {
                    format!("{waiting}: unknown delivery state (update atm)")
                }
                None => {
                    status.map_or_else(|| waiting.clone(), |status| format!("{status}, {waiting}"))
                }
            })
        } else {
            status
        };
        if let Some(detail) = detail {
            lines.push(format!("{shown}: {detail}"));
        }
    }
    lines
}

/// With `--json`: one line per agent of a paired daemon, with a `"peer"` field, and one per paired daemon
/// that did not answer.
fn peer_json(peers: &PeerListResult) -> Vec<serde_json::Value> {
    let mut lines = Vec::new();
    for peer in &peers.peers {
        match &peer.state {
            PeerState::Asking => {
                lines.push(serde_json::json!({"peer": peer.name, "state": "asking"}))
            }
            PeerState::Unknown => {
                lines.push(serde_json::json!({"peer": peer.name, "state": "unknown"}))
            }
            PeerState::Answered { agents } => {
                lines.extend(agents.iter().map(|agent| {
                    serde_json::json!({
                        "peer": peer.name, "id": agent.id, "running": true, "summary": agent.summary,
                    })
                }));
            }
            PeerState::Unreachable { since } => lines.push(serde_json::json!({
                "peer": peer.name, "state": "unreachable", "since": since,
            })),
            PeerState::Refused { since, reason } => {
                let mut row =
                    serde_json::json!({"peer": peer.name, "state": "refused", "since": since});
                if let (Some(row), Some(reason)) = (row.as_object_mut(), reason) {
                    row.insert("reason".to_owned(), serde_json::json!(reason));
                }
                lines.push(row);
            }
            PeerState::Off { reason } => lines.push(serde_json::json!({
                "peer": peer.name, "state": "off", "reason": reason,
            })),
        }
        if let Some(queue) = &peer.queue {
            lines.push(serde_json::json!({"peer": peer.name, "state": "queued", "queue": queue}));
        }
    }
    lines
}

/// `<id>  <running|stopped>  <summary>`, one line per entry, ids padded to one width; no summary, no third column.
fn list_lines(entries: &[ListEntry], tty: bool) -> String {
    let width = entries
        .iter()
        .map(|e| e.id.chars().count())
        .max()
        .unwrap_or(0);
    let lines: Vec<String> = entries
        .iter()
        .map(|e| {
            let state = if e.running { "running" } else { "stopped" };
            let mut line = format!("{:<width$}  {state}", line_shown(&e.id, tty));
            if !e.summary.is_empty() {
                line.push_str("  ");
                line.push_str(&line_shown(&e.summary, tty));
            }
            line
        })
        .collect();
    lines.join("\n")
}

/// What `atm list` prints: one row per running agent (working or idle and for how long, the latest step, model,
/// context tokens, summary), then one per seat not running.
fn agent_rows(agents: &[AgentStatus], stopped: &[ListEntry], now: u64, tty: bool) -> String {
    let mut rows: Vec<[String; 6]> = agents
        .iter()
        .map(|a| {
            let (state, step) = match &a.work {
                Work::Idle => ("idle".to_owned(), String::new()),
                Work::Working { since, step, .. } => (
                    format!("working {}", chat::elapsed(now.saturating_sub(*since))),
                    step.clone().unwrap_or_default(),
                ),
            };
            [
                a.id.clone(),
                state,
                step,
                a.model.clone().unwrap_or_default(),
                a.context_tokens
                    .map(|n| rounded_tokens(n, 1_000, 'k'))
                    .unwrap_or_default(),
                a.summary.clone(),
            ]
        })
        .collect();
    rows.extend(stopped.iter().map(|e| {
        [
            e.id.clone(),
            "stopped".to_owned(),
            String::new(),
            String::new(),
            String::new(),
            e.summary.clone(),
        ]
    }));
    let width = |column: usize| {
        rows.iter()
            .filter_map(|row| row.get(column))
            .map(|cell| cell.chars().count())
            .max()
            .unwrap_or(0)
    };
    // A column empty in every row is left out.
    let widths: [_; 6] = std::array::from_fn(width);
    let lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let mut line = String::new();
            for (cell, width) in row.iter().zip(widths).filter(|(_, width)| *width > 0) {
                let cell = line_shown(cell, tty);
                line.push_str(&format!("{cell:<width$}  "));
            }
            line.trim_end().to_owned()
        })
        .collect();
    lines.join("\n")
}

/// Prints the trace lines kept back as plain text: the last `TRACE_LINES` of them.
fn say_backlog(
    out: &mut impl Write,
    id: &str,
    backlog: &mut Vec<TraceLine>,
    tty: bool,
) -> Result<(), String> {
    let text: Vec<String> = backlog
        .drain(..)
        .filter_map(|line| trace_text(id, &line))
        .collect();
    let skipped = text.len().saturating_sub(TRACE_LINES);
    if skipped > 0 {
        say(
            out,
            format!("({skipped} earlier lines not shown; --json prints them all)"),
        )?;
    }
    for line in text.iter().skip(skipped) {
        say(out, cut_line(line, tty))?;
    }
    Ok(())
}

/// One trace line of agent `id` as `atm trace` prints it; `None` for the lines that only mark where the stream is.
fn trace_text(id: &str, line: &TraceLine) -> Option<String> {
    Some(match line {
        TraceLine::Turn(t) => {
            let mut text = format!("turn {}  {}", t.turn, chat::clock(t.at));
            if let Some(message) = &t.message {
                text.push_str(&format!("  {message}"));
            }
            if let Some(schedule) = &t.schedule {
                text.push_str(&format!(" from schedule {schedule}"));
            } else if let Some(from) = &t.from {
                text.push_str(&format!(" from {from}"));
            }
            text
        }
        TraceLine::Step(s) => match &s.kind {
            StepKind::Thinking { text } => format!("  {} thinking  {text}", s.n),
            StepKind::ToolCall { tool, label } => format!("  {} {tool}  {label}", s.n),
            StepKind::ToolResult { call, ok, size } => {
                let of = call.map(|call| format!(" of {call}")).unwrap_or_default();
                let ok = if *ok { "ok" } else { "failed" };
                format!("  {} result{of}  {ok}, {}", s.n, chat::size(*size))
            }
            StepKind::Text { text } => format!("  {} text  {text}", s.n),
        },
        TraceLine::Cut { turn, left_out } => format!(
            "  … {left_out} earlier lines of turn {turn} left out (a trace read sends at most 1 MiB); atm trace {id} --before {} reads turn {turn} alone",
            turn + 1
        ),
        TraceLine::Ended(e) => {
            let how = match &e.how {
                Ended::Answered => "answered".to_owned(),
                Ended::Interrupted { by } => format!("interrupted by {by}"),
                Ended::Error { why } => format!("error: {why}"),
                Ended::Stopped => "the agent stopped".to_owned(),
            };
            let mut text = format!("turn {} ended {}: {how}", e.turn, chat::clock(e.at));
            if let Some(usage) = &e.usage {
                push_turn_usage(&mut text, usage);
            }
            text
        }
        TraceLine::Run(_) | TraceLine::Live(_) | TraceLine::End(_) => return None,
    })
}

fn push_turn_usage(text: &mut String, usage: &TurnUsage) {
    if let Some(n) = usage.calls {
        text.push_str(&format!(" · {n} {}", if n == 1 { "call" } else { "calls" }));
    }
    let mut separator = " · ";
    for (label, n) in [
        ("in", usage.input),
        ("cached", usage.cache_read),
        ("wrote", usage.cache_write),
        ("out", usage.output),
        ("subagents", usage.sub_tokens),
        ("context", usage.context),
    ] {
        if let Some(n) = n {
            text.push_str(&format!("{separator}{label} {}", short_tokens(n)));
            separator = ", ";
        }
    }
    if let Some(cost) = usage.cost {
        text.push_str(" · ");
        text.push_str(&turn_cost(cost));
    }
}

fn short_tokens(n: u64) -> String {
    let (divisor, suffix) = match n {
        0..1_000 => return n.to_string(),
        1_000..1_000_000 => (1_000.0, 'k'),
        _ => (1_000_000.0, 'M'),
    };
    let scaled = format!("{:.1}", n as f64 / divisor);
    format!("{}{suffix}", scaled.trim_end_matches(".0"))
}

fn turn_cost(cost: f64) -> String {
    if 0.0 < cost && cost < 0.000_001 {
        return "<$0.000001".into();
    }
    if 0.0 < cost && cost < 0.01 {
        return format!("${}", format!("{cost:.6}").trim_end_matches('0'));
    }
    format!("${cost:.2}")
}

/// `text` on one line, at most `TRACE_WIDTH` characters.
fn cut_line(text: &str, tty: bool) -> String {
    let flat: String = text
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join(" ⏎ ");
    let shown = line_shown(&flat, tty);
    if shown.chars().count() > TRACE_WIDTH {
        let mut cut: String = shown.chars().take(TRACE_WIDTH - 1).collect();
        cut.push('…');
        cut
    } else {
        shown.into_owned()
    }
}

/// Round to the nearest whole unit, with half units rounded up.
fn rounded_tokens(tokens: u64, unit: u64, suffix: char) -> String {
    let rounded = tokens / unit + u64::from(tokens % unit >= unit / 2);
    format!("{rounded}{suffix}")
}

fn push_context(text: &mut String, context: Option<ContextUsage>) {
    if let Some(ContextUsage {
        used,
        window,
        percent,
    }) = context
    {
        text.push_str("\ncontext: ");
        text.push_str(&rounded_tokens(used, 1_000, 'k'));
        if let Some(percent) = percent {
            let window = if window >= 1_000_000 {
                rounded_tokens(window, 1_000_000, 'M')
            } else {
                rounded_tokens(window, 1_000, 'k')
            };
            text.push_str(&format!(" of {window} ({percent}%)"));
        }
    }
}

/// What `atm me` prints: `@<login>`, `<id> (ephemeral)`, or the seat as `atm seat show` prints it plus the seat's
/// own folders. An agent also gets its own context usage when known.
fn me_lines(me: &MeResult, tty: bool) -> String {
    match me {
        MeResult::Check { seat } => format!("check of seat {seat}"),
        MeResult::Channel {
            name,
            people,
            owner,
        } => {
            let people = people
                .iter()
                .map(|name| format!("@{name}"))
                .collect::<Vec<_>>();
            if let Some(owner) = owner {
                let mut who = format!("channel {name}, speaking for @{owner}");
                if !people.is_empty() {
                    who.push_str(&format!(" and as {}", people.join(", ")));
                }
                who
            } else if people.is_empty() {
                format!("channel {name}, speaking as nobody (no listed person on its people line)")
            } else {
                format!("channel {name}, speaking as {}", people.join(", "))
            }
        }
        MeResult::Person { address, unboxed } => {
            let mut text = line_shown(address, tty).into_owned();
            if *unboxed {
                text.push_str("\nsandbox: none (machine setting) — UNBOXED");
            }
            text
        }
        MeResult::Agent {
            id,
            context,
            unboxed,
        } => {
            let mut text = format!("{} (ephemeral)", line_shown(id, tty));
            if *unboxed {
                text.push_str("\nsandbox: none (machine setting) — UNBOXED");
            }
            push_context(&mut text, *context);
            text
        }
        MeResult::Seat {
            view,
            context,
            soul_path,
            notes_dir,
            handover_path,
            local_skills_dir,
            schedules,
        } => {
            let mut text = seat_lines(view, tty);
            push_context(&mut text, *context);
            if let Some(path) = soul_path {
                text.push_str(&format!(
                    "\nsoul path: {} (edits take effect at the next start)",
                    line_shown(&path.display().to_string(), tty)
                ));
            }
            for (label, path) in [
                ("notes", notes_dir),
                ("handover", handover_path),
                ("local skills", local_skills_dir),
            ] {
                text.push_str(&format!(
                    "\n{label}: {}",
                    line_shown(&path.display().to_string(), tty)
                ));
            }
            if !schedules.is_empty() {
                text.push_str(&format!(
                    "\nschedules ({}):",
                    atm_core::render::SCHEDULE_HOLD
                ));
                for view in schedules {
                    text.push_str("\n  ");
                    text.push_str(&schedule_line(view, now_ms(), tty));
                }
            }
            text
        }
    }
}

/// Choices as `atm seat choices` prints them without `--json`: current marker (`*` or space),
/// kind, name, source, and optional description, aligned into columns.
fn seat_choices_lines(rows: &[SeatChoice], tty: bool) -> String {
    let formatted: Vec<(&'static str, &'static str, String, &'static str, String)> = rows
        .iter()
        .map(|row| {
            let mark = if row.current { "*" } else { " " };
            let kind = match row.kind {
                ChoiceKind::Skill => "skill",
                ChoiceKind::Mcp => "mcp",
                ChoiceKind::Model => "model",
                ChoiceKind::Effort => "effort",
            };
            let name = line_shown(&row.name, tty).into_owned();
            let source = match row.source {
                ChoiceSource::Seat => "seat",
                ChoiceSource::Default => "default",
                ChoiceSource::Library => "library",
                ChoiceSource::Harness => "harness",
                ChoiceSource::Missing => "missing",
            };
            let description = line_shown(&row.description, tty).into_owned();
            (mark, kind, name, source, description)
        })
        .collect();
    let kind_w = formatted
        .iter()
        .map(|(_, k, _, _, _)| k.len())
        .max()
        .unwrap_or(0);
    let name_w = formatted
        .iter()
        .map(|(_, _, n, _, _)| n.chars().count())
        .max()
        .unwrap_or(0);
    let source_w = formatted
        .iter()
        .map(|(_, _, _, s, _)| s.len())
        .max()
        .unwrap_or(0);
    let lines: Vec<String> = formatted
        .into_iter()
        .map(|(mark, kind, name, source, description)| {
            let mut line = format!("{mark} {kind:<kind_w$}  {name:<name_w$}  {source:<source_w$}");
            if !description.is_empty() {
                line.push_str("  ");
                line.push_str(&description);
            }
            line.trim_end().to_owned()
        })
        .collect();
    lines.join("\n")
}

/// A seat as `atm seat show` prints it without `--json`: name and state, summary, section, defaults, voice, `manage`,
/// sandbox, skills and MCPs tagged with where they come from, then responsibilities indented two spaces. MCP
/// definitions and sandbox `env` values are left out: they may hold secrets.
fn seat_lines(v: &SeatView, tty: bool) -> String {
    let one = |text: &str| line_shown(text, tty).into_owned();
    let path = |p: &Path| one(&p.display().to_string());
    let paths = |ps: &[PathBuf]| ps.iter().map(|p| path(p)).collect::<Vec<_>>().join(", ");
    let state = if v.running { "running" } else { "stopped" };
    let mut lines = vec![
        format!("{}  {state}", one(&v.name)),
        format!("summary: {}", one(&v.summary)),
    ];
    if let Some(lead) = &v.lead {
        lines.push(format!("lead: {}", one(lead)));
    }
    if let Some(section) = &v.section {
        lines.push(format!("section: {}", one(section)));
    }
    if let Some(voice) = &v.voice {
        lines.push(format!("voice: {}", one(voice)));
    }
    if let Some(h) = &v.harness {
        lines.push(format!("harness: {}", one(h)));
    }
    if let Some(m) = &v.model {
        lines.push(format!("model: {}", one(m)));
    }
    if let Some(e) = &v.effort {
        lines.push(format!("effort: {}", one(e)));
    }
    if let Some(d) = &v.dir {
        lines.push(format!("dir: {}", path(d)));
    }
    lines.push(format!("manage: {}", v.manage));
    let s = &v.sandbox;
    let mut sandbox = Vec::new();
    if !s.ro.is_empty() {
        sandbox.push(format!("ro {}", paths(&s.ro)));
    }
    if !s.rw.is_empty() {
        sandbox.push(format!("rw {}", paths(&s.rw)));
    }
    if let Some(list) = &s.logins {
        sandbox.push(format!(
            "logins {}",
            list.iter().map(|p| path(p)).collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(a) = &s.auth_dir {
        sandbox.push(format!("auth_dir {}", path(a)));
    }
    if s.offline {
        sandbox.push("offline".to_owned());
    }
    if let Some(g) = &s.git {
        sandbox.push(format!("git {}", one(g)));
    }
    if !s.env.is_empty() {
        let names: Vec<String> = s.env.keys().map(|k| one(k)).collect();
        sandbox.push(format!("env {}", names.join(", ")));
    }
    lines.push(if v.unboxed {
        "sandbox: none (machine setting) — UNBOXED".to_owned()
    } else if sandbox.is_empty() {
        "sandbox: default".to_owned()
    } else {
        format!("sandbox: {}", sandbox.join("; "))
    });
    let tagged = |label: &str, items: Vec<(String, &str)>, lines: &mut Vec<String>| {
        if items.is_empty() {
            lines.push(format!("{label}: none"));
            return;
        }
        lines.push(format!("{label}:"));
        let width = items
            .iter()
            .map(|(n, _)| n.chars().count())
            .max()
            .unwrap_or(0);
        for (name, tag) in items {
            lines.push(format!("  {name:<width$}  {tag}"));
        }
    };
    let skills = v
        .skills
        .iter()
        .map(|k| {
            let tag = match k.source {
                SkillSource::Baseline => "baseline",
                SkillSource::Shared => "shared",
                SkillSource::Local => "local",
            };
            (one(&k.name), tag)
        })
        .collect();
    tagged("skills", skills, &mut lines);
    let mcps = v
        .mcps
        .iter()
        .map(|m| {
            let tag = match m.source {
                McpSource::Shared => "shared",
                McpSource::Local => "local",
            };
            (one(&m.name), tag)
        })
        .collect();
    tagged("mcps", mcps, &mut lines);
    lines.push(match v.soul_bytes {
        Some(n) => format!("soul: present ({n} bytes)"),
        None => "soul: none".to_owned(),
    });
    if v.responsibilities.trim().is_empty() {
        lines.push("responsibilities: none".to_owned());
    } else {
        lines.push("responsibilities:".to_owned());
        for line in v.responsibilities.trim_end().lines() {
            lines.push(format!("  {}", shown(line, tty)));
        }
    }
    lines.join("\n")
}

/// `seat.new`'s parameters: flags over `-f`'s seat defaults, with relative paths joined to `cwd`.
/// A file that sets `id`, `wrapper` or `args` is refused: a seat has nowhere to keep them.
fn seat_new_params(s: SeatNewArgs, file: AgentFile, cwd: &Path) -> Result<SeatNewParams, String> {
    if file.id.is_some() || !file.wrapper.is_empty() || !file.args.is_empty() {
        return Err(
            "a seat's agent file may set harness, model, effort, dir, manage and [sandbox] only"
                .into(),
        );
    }
    let f = s.fields;
    let mut sandbox = file.sandbox;
    if !f.logins.is_empty() {
        sandbox.logins = Some(f.logins);
        sandbox.auth_dir = None;
    }
    let mut sandbox = resolve_sandbox(sandbox, cwd);
    for (paths, adds) in [(&mut sandbox.ro, f.ro), (&mut sandbox.rw, f.rw)] {
        for path in adds {
            let path = resolve_relative(path, cwd);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    Ok(SeatNewParams {
        responsibilities: responsibilities(f.responsibilities, f.responsibilities_file.as_deref())?
            .unwrap_or_default(),
        soul: read_soul_file(f.soul_file.as_deref())?,
        name: f.name,
        summary: f.summary.unwrap_or_default(),
        lead: f.lead,
        voice: f.voice,
        harness: f.harness.or(file.harness),
        model: f.model.or(file.model),
        effort: f.effort.or(file.effort),
        dir: f.dir.or(file.dir).map(|d| resolve_relative(d, cwd)),
        skills: f.skills,
        mcps: f.mcps,
        manage: s.manage || file.manage.unwrap_or(false),
        sandbox,
    })
}

/// `seat.update`'s parameters: only what the flags name; a repeated `--skill` or `--mcp` replaces the whole list.
fn seat_update_params(s: SeatUpdateArgs, cwd: &Path) -> Result<SeatUpdateParams, String> {
    let f = s.fields;
    let list = |items: Vec<ValidId>| (!items.is_empty()).then_some(items);
    let paths = |items: Vec<PathBuf>| {
        items
            .into_iter()
            .map(|p| resolve_relative(p, cwd))
            .collect()
    };
    Ok(SeatUpdateParams {
        responsibilities: responsibilities(f.responsibilities, f.responsibilities_file.as_deref())?,
        soul: read_soul_file(f.soul_file.as_deref())?,
        name: f.name,
        summary: f.summary,
        lead: if s.no_lead {
            Some(None)
        } else {
            f.lead.map(Some)
        },
        section: if s.no_section {
            Some(None)
        } else {
            s.section.map(Some)
        },
        voice: if s.no_voice {
            Some(None)
        } else {
            f.voice.map(Some)
        },
        harness: f.harness.map(Some),
        model: f.model.map(Some),
        effort: f.effort,
        dir: f.dir.map(|d| Some(resolve_relative(d, cwd))),
        logins: if s.clear_logins {
            Some(None)
        } else {
            (!f.logins.is_empty()).then(|| Some(paths(f.logins)))
        },
        skills: list(f.skills),
        mcps: list(f.mcps),
        manage: if s.manage {
            Some(true)
        } else if s.no_manage {
            Some(false)
        } else {
            None
        },
        sandbox: None,
        drop: paths(s.drop),
        ro_add: paths(f.ro),
        rw_add: paths(f.rw),
    })
}

/// `--responsibilities TEXT`, or the contents of `--responsibilities-file PATH`; `None` when neither is given.
fn responsibilities(text: Option<String>, file: Option<&Path>) -> Result<Option<String>, String> {
    match file {
        Some(path) => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| format!("cannot read responsibilities file {}: {e}", path.display())),
        None => Ok(text),
    }
}

/// Read the caller's file here, never on the daemon's behalf. Bound the read before building a wire request.
fn read_soul_file(path: Option<&Path>) -> Result<Option<String>, String> {
    use atm_core::seat::MAX_SOUL_BYTES;
    use std::io::Read;

    let Some(path) = path else { return Ok(None) };
    let error =
        |why: &dyn std::fmt::Display| format!("cannot read soul file {}: {why}", path.display());
    let file = std::fs::File::open(path).map_err(|e| error(&e))?;
    let mut bytes = Vec::new();
    file.take((MAX_SOUL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| error(&e))?;
    if bytes.len() > MAX_SOUL_BYTES {
        return Err(error(&format!(
            "exceeds the {MAX_SOUL_BYTES}-byte soul limit"
        )));
    }
    String::from_utf8(bytes).map(Some).map_err(|e| error(&e))
}

/// Prints the second line of a waiting `send`. An answer that is a notice (the recipient stopped, or its turn
/// ended without an answer) is a failure.
fn answered(
    out: &mut impl Write,
    sent: &Sent,
    reply: Option<Message>,
    tty: bool,
) -> Result<ExitCode, String> {
    match reply {
        None => say(
            out,
            format!(
                "no answer yet to {}; any later reply will arrive as a message",
                sent.id
            ),
        )?,
        Some(m) if m.notice => {
            if let Some(source) = atm_core::render::peer_notice_attribution(&m) {
                say(out, source)?;
            }
            say(out, shown(&m.body, tty))?;
            return Ok(ExitCode::FAILURE);
        }
        Some(m) => say(out, format!("{}: {}", m.from, shown(&m.body, tty)))?,
    }
    Ok(ExitCode::SUCCESS)
}

/// One message as `atm history` prints it: `<id>  <from>  <body>`, `  (reply to <id>)` after a reply's first line,
/// later body lines indented four spaces.
fn entry(m: &Message, tty: bool) -> String {
    let mut lines = m.body.lines();
    // A firing is not a message from the person who set it: it says whose schedule it is.
    let from = match &m.firing {
        Some(f) => format!(
            "[schedule {} set by {} for {}, try {}]",
            f.schedule, m.from, f.for_, f.attempt
        ),
        None if m.notice && !m.from.is_local() && m.origin.is_none() => {
            format!("a notice from this atm about {}", m.from)
        }
        None => atm_core::render::peer_notice_attribution(m).unwrap_or_else(|| m.from.to_string()),
    };
    let mut text = format!("{}  {}  {}", m.id, from, lines.next().unwrap_or(""));
    if let Some(id) = &m.reply_to {
        text.push_str(&format!("  (reply to {id})"));
    }
    if let Some(id) = &m.edits {
        text.push_str(&format!("  (edits {id})"));
    }
    if m.withdrawn {
        text.push_str("  (withdrawn)");
    }
    for line in lines {
        text.push_str("\n    ");
        text.push_str(line);
    }
    shown(&text, tty).into_owned()
}

/// `text` as shown on a terminal (`tty`): each control character other than newline and tab as a visible escape,
/// `\x1b` or `\u{9b}`, so a message cannot drive the reader's terminal. Elsewhere `text` unchanged.
fn shown(text: &str, tty: bool) -> Cow<'_, str> {
    escaped(text, tty, |c| c.is_control() && c != '\n' && c != '\t')
}

/// As `shown`, for text that must stay on one line (an id, a summary, a file name): on a terminal newline and tab
/// are escaped too, so a name cannot add a row to a table.
fn line_shown(text: &str, tty: bool) -> Cow<'_, str> {
    escaped(text, tty, char::is_control)
}

fn escaped(text: &str, tty: bool, hidden: impl Fn(char) -> bool) -> Cow<'_, str> {
    if !tty || !text.contains(&hidden) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        let n = c as u32;
        if !hidden(c) {
            out.push(c);
        } else if n < 0x80 {
            out.push_str(&format!("\\x{n:02x}"));
        } else {
            out.push_str(&format!("\\u{{{n:x}}}"));
        }
    }
    Cow::Owned(out)
}

/// A send's address and text words. With `--reply-to` there is no TO: a lone word is the text, and more than
/// one cannot be told from a TO before the text.
fn addressed(
    to: Option<String>,
    reply_to: Option<&str>,
    text: Vec<String>,
) -> Result<(Option<String>, Vec<String>), String> {
    let Some(id) = reply_to else {
        return Ok((to, text));
    };
    let words = unaddressed_words(to, text).map_err(|_| format!(
        "--reply-to takes no NAME: the message goes to the other side of {id}; put the message in quotes"
    ))?;
    Ok((None, words))
}

fn unaddressed_words(to: Option<String>, text: Vec<String>) -> Result<Vec<String>, ()> {
    let mut words = to.into_iter().chain(text);
    let first = words.next();
    if words.next().is_some() {
        return Err(());
    }
    Ok(first.into_iter().collect())
}

/// The TEXT words joined by single spaces; with none, everything on `input` less its trailing newlines.
fn body(words: Vec<String>, mut input: impl Read) -> Result<String, String> {
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    let mut text = String::new();
    input
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read the message from standard input: {e}"))?;
    let mut end = text.as_str();
    while let Some(rest) = end.strip_suffix('\n') {
        end = rest.strip_suffix('\r').unwrap_or(rest);
    }
    text.truncate(end.len());
    Ok(text)
}

/// `off` is `None`; `<n>s`, `<n>m` or `<n>h` is that many milliseconds.
fn quiet_for(text: &str) -> Result<Option<u64>, String> {
    if text == "off" {
        return Ok(None);
    }
    let bad = || format!("bad duration '{text}': use 90s, 20m or 1h");
    let (digits, unit_ms) = [("s", 1_000), ("m", 60_000), ("h", 3_600_000)]
        .into_iter()
        .find_map(|(unit, ms)| Some((text.strip_suffix(unit)?, ms)))
        .ok_or_else(bad)?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit_ms))
        .map(Some)
        .ok_or_else(bad)
}

fn load_agent_file(path: Option<&Path>) -> Result<AgentFile, String> {
    let Some(path) = path else {
        return Ok(AgentFile::default());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read agent file {}: {e}", path.display()))?;
    parse_agent_file(&text).map_err(|e| format!("invalid agent file {}: {e}", path.display()))
}

/// The CLI's `history --json` format, which outside connectors read (connector contract 1 in
/// `crates/channels/README.md`). Adding a new optional field keeps `v`; renaming, removing,
/// or changing the meaning or type of a field bumps `v` and requires updating the format test.
#[derive(Serialize)]
struct HistoryJsonLine<'a> {
    v: u32,
    #[serde(flatten)]
    message: &'a Message,
}

/// Prints one line.
/// `value` as one line of JSON, for a program to read.
fn json_line(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("cannot print as JSON: {e}"))
}

fn print_usage(out: &mut impl Write, rows: &[UsageRow]) -> Result<(), String> {
    let zone = jiff::tz::TimeZone::system();
    let mut harness_width = "HARNESS".len();
    let mut login_width = "LOGIN".len();
    let mut window_width = "WINDOW".len();
    let data: Vec<_> = rows
        .iter()
        .map(|r| {
            let harness = line_shown(&r.harness, true);
            let login = line_shown(r.login.as_deref().unwrap_or("-"), true);
            let window = line_shown(r.window.as_deref().unwrap_or("-"), true);
            let window = if r.binding {
                format!("{window} *").into()
            } else {
                window
            };
            harness_width = harness_width.max(harness.chars().count());
            login_width = login_width.max(login.chars().count());
            window_width = window_width.max(window.chars().count());
            (harness, login, window, r)
        })
        .collect();
    say(
        out,
        format_args!(
            "{:<harness_width$}  {:<login_width$}  {:<window_width$}  {:>4}  {}",
            "HARNESS", "LOGIN", "WINDOW", "USED", "RESETS"
        ),
    )?;
    for (harness, login, window, r) in data {
        let prefix = format!("{harness:<harness_width$}  {login:<login_width$}");
        if let Some(error) = &r.error {
            say(out, format_args!("{prefix}  {}", line_shown(error, true)))?;
        } else {
            let used = r
                .used_percent
                .map_or_else(|| "-".into(), |p| format!("{p:.0}%"));
            let resets = r
                .resets_at
                .and_then(|t| jiff::Timestamp::from_second(t).ok())
                .map_or_else(
                    || "-".into(),
                    |t| t.to_zoned(zone.clone()).strftime("%b %d %H:%M").to_string(),
                );
            say(
                out,
                format_args!("{prefix}  {window:<window_width$}  {used:>4}  {resets}"),
            )?;
        }
    }
    Ok(())
}

fn person_line(entry: impl Into<PersonListEntry>) -> String {
    let entry = entry.into();
    let mut line = format!("@{}", entry.name);
    match entry.reach.as_deref() {
        None => {}
        Some([]) => line.push_str(" (owner)"),
        Some(reach) => {
            let reach = reach.iter().map(AgentId::as_str).collect::<Vec<_>>();
            line.push_str(&format!(" may reach {}", reach.join(", ")));
        }
    }
    if let Some(assistant) = &entry.assistant {
        line.push_str(&format!("; assistant {assistant}"));
    }
    if let Some(tz) = &entry.tz {
        line.push_str(&format!("; time zone {tz}"));
    }
    line
}

fn add_attachments(
    params: &mut SendParams,
    paths: Vec<PathBuf>,
    plain: Vec<PathBuf>,
) -> Result<(), String> {
    use std::fmt::Write as _;
    let inputs = paths
        .into_iter()
        .map(|path| (path, false))
        .chain(plain.into_iter().map(|path| (path, true)));
    for (position, (path, force_plain)) in inputs.enumerate() {
        let absolute =
            std::path::absolute(&path).map_err(|e| format!("invalid attachment path: {e}"))?;
        let image = if force_plain {
            false
        } else if let Some(ext) = absolute.extension() {
            ext.to_str().is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "webp"
                )
            })
        } else {
            atmd::attachment_is_picture(&absolute)
                .map_err(|e| format!("cannot open attachment {}: {e}", position + 1))?
        };
        let path = absolute
            .into_os_string()
            .into_string()
            .map_err(|_| "attachment paths must be UTF-8".to_owned())?;
        if image {
            let number = u32::try_from(params.images.len() + 1).map_err(|e| e.to_string())?;
            write!(params.body, "\n[Image #{number}]").map_err(|e| e.to_string())?;
            params.images.push(atm_protocol::SendImage { number, path });
        } else {
            params.files.push(path);
        }
    }
    Ok(())
}

fn history_file(
    paths: &Paths,
    params: HistoryFileParams,
    dest: Option<&Path>,
    out: &mut impl Write,
) -> Result<ExitCode, String> {
    let params = serde_json::to_value(params).map_err(|e| e.to_string())?;
    let mut lines = client::open(&paths.socket(), "history.file", params, FIRST_LINE_WAIT)
        .map_err(|e| e.to_string())?;
    let header = match lines.next(Some(FIRST_LINE_WAIT)) {
        Ok(line) => line,
        Err(client::CallError::Daemon(e)) if e.code == code::FILE_NOT_NAMED => {
            eprintln!("atm: {}", e.message);
            return Ok(ExitCode::from(3));
        }
        Err(client::CallError::Daemon(e)) if e.code == code::FILE_OUTSIDE_FOLDERS => {
            eprintln!("atm: {}", e.message);
            return Ok(ExitCode::from(4));
        }
        Err(e) => return Err(e.to_string()),
    };
    let invalid = "atmd returned an incomplete or invalid file";
    let Some(HistoryFileLine::File { bytes, .. }) =
        header.and_then(|value| serde_json::from_value(value).ok())
    else {
        return Err(invalid.into());
    };

    // Don't replace an output file until the complete stream has been checked.
    let disk = |e| format!("cannot save file: {e}");
    let mut staged = if let Some(dest) = dest {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Some(tempfile::NamedTempFile::new_in(parent).map_err(disk)?)
    } else {
        None
    };
    let writer: &mut dyn Write = match &mut staged {
        Some(file) => file,
        None => out,
    };
    let mut remaining = bytes;
    while let Some(value) = lines.next(None).map_err(|e| e.to_string())? {
        let HistoryFileLine::Chunk(chunk) = serde_json::from_value(value).map_err(|_| invalid)?
        else {
            return Err(invalid.into());
        };
        let chunk = STANDARD.decode(chunk).map_err(|_| invalid)?;
        if chunk.is_empty() || chunk.len() as u64 > remaining {
            return Err(invalid.into());
        }
        writer.write_all(&chunk).map_err(disk)?;
        remaining -= chunk.len() as u64;
    }
    if remaining != 0 {
        return Err(invalid.into());
    }
    writer.flush().map_err(disk)?;
    if let (Some(file), Some(dest)) = (staged, dest) {
        file.persist(dest).map_err(|e| disk(e.error))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn say(out: &mut impl Write, line: impl Display) -> Result<(), String> {
    writeln!(out, "{line}").map_err(|e| format!("cannot print: {e}"))
}

/// Sends one request to atmd and decodes its result.
fn call<T: DeserializeOwned>(
    paths: &Paths,
    method: &str,
    params: &impl Serialize,
    wait: Duration,
) -> Result<T, String> {
    next(&mut open(paths, method, params, wait)?, Some(wait))
}

/// Sends one request whose reply may have more than one line. `wait` bounds the write.
fn open(
    paths: &Paths,
    method: &str,
    params: &impl Serialize,
    wait: Duration,
) -> Result<client::Lines, String> {
    let params = serde_json::to_value(params).map_err(|e| e.to_string())?;
    client::open(&paths.socket(), method, params, wait).map_err(|e| e.to_string())
}

/// Reads and decodes the next reply line. `None` for `wait`: no limit.
fn next<T: DeserializeOwned>(
    lines: &mut client::Lines,
    wait: Option<Duration>,
) -> Result<T, String> {
    let value = lines
        .next(wait)
        .map_err(|e| e.to_string())?
        .ok_or("atmd closed the connection without a full reply")?;
    serde_json::from_value(value).map_err(|e| format!("unexpected reply from atmd: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::seat::{McpServer, ResolvedMcp, ResolvedSkill};

    fn start(argv: &[&str]) -> StartArgs {
        match Cli::parse_args(argv).unwrap().command {
            Command::Start(s) => s,
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn parse_defaults() {
        let s = start(&["atm", "start"]);
        assert!(s.id.is_none() && s.file.is_none() && s.harness.is_none() && s.model.is_none());
        assert!(s.dir.is_none() && s.auth_dir.is_none());
        assert!(s.wrapper.is_empty() && s.args.is_empty());
    }

    #[test]
    fn parse_full() {
        let s = start(&[
            "atm",
            "start",
            "reviewer",
            "-f",
            "chief.md",
            "--harness",
            "claude",
            "--model",
            "opus",
            "--dir",
            "/x",
            "--auth-dir",
            "~/.claude-b",
            "--wrapper",
            "/usr/bin/env",
            "A=1",
            "box",
            "--open",
            "--",
            "--verbose",
            "-p",
        ]);
        assert_eq!(s.id.as_deref(), Some("reviewer"));
        assert_eq!(s.file.as_deref(), Some(std::path::Path::new("chief.md")));
        assert_eq!(s.harness.as_deref(), Some("claude"));
        assert_eq!(s.model.as_deref(), Some("opus"));
        assert_eq!(s.dir.as_deref(), Some(std::path::Path::new("/x")));
        assert_eq!(
            s.auth_dir.as_deref(),
            Some(std::path::Path::new("~/.claude-b"))
        );
        assert_eq!(s.wrapper, ["/usr/bin/env", "A=1", "box", "--open"]);
        assert_eq!(s.args, ["--verbose", "-p"]);
    }

    #[test]
    fn args_without_wrapper() {
        let s = start(&["atm", "start", "--", "--verbose", "-p"]);
        assert!(s.wrapper.is_empty());
        assert_eq!(s.args, ["--verbose", "-p"]);
    }

    #[test]
    fn wrapper_needs_a_command() {
        assert!(Cli::parse_args(["atm", "start", "--wrapper", "--", "-p"]).is_err());
    }

    #[test]
    fn prompt_is_gone() {
        assert!(Cli::parse_args(["atm", "start", "--prompt", "hi"]).is_err());
    }

    #[test]
    fn stop_needs_id() {
        assert!(Cli::parse_args(["atm", "stop"]).is_err());
    }

    #[test]
    fn send_needs_to() {
        assert!(Cli::parse_args(["atm", "send"]).is_err());
        assert!(Cli::parse_args(["atm", "send", "--wait"]).is_err());
        match Cli::parse_args(["atm", "send", "reviewer", "--blocker", "hi"])
            .unwrap()
            .command
        {
            Command::Send(s) => {
                assert_eq!(s.to.as_deref(), Some("reviewer"));
                assert!(s.reply_to.is_none() && s.blocker && !s.wait);
                assert_eq!(s.text, ["hi"]);
            }
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn send_with_reply_to_takes_one_text_and_no_name() {
        let send = |args: &[&str]| match Cli::parse_args(args).unwrap().command {
            Command::Send(s) => addressed(s.to, s.reply_to.as_deref(), s.text),
            other => panic!("parsed as {other:?}"),
        };
        let words = |w: &[&str]| w.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            send(&["atm", "send", "--reply-to", "m3", "two words"]).unwrap(),
            (None, words(&["two words"]))
        );
        assert_eq!(
            send(&["atm", "send", "--reply-to", "m3"]).unwrap(),
            (None, Vec::new()),
            "the text comes from standard input"
        );
        assert_eq!(
            send(&["atm", "send", "reviewer", "two", "words"]).unwrap(),
            (Some("reviewer".into()), words(&["two", "words"]))
        );
        let refused = send(&["atm", "send", "--reply-to", "m3", "reviewer", "hi"]).unwrap_err();
        assert_eq!(
            refused,
            "--reply-to takes no NAME: the message goes to the other side of m3; put the message in quotes"
        );
    }

    #[test]
    fn text_words_are_joined() {
        let words = ["look", "at  PR", "12"].map(String::from).to_vec();
        assert_eq!(body(words, &b"ignored"[..]).unwrap(), "look at  PR 12");
        assert_eq!(body(vec![], &b"a\n b"[..]).unwrap(), "a\n b");
        assert!(body(vec![], &b"\xff"[..]).is_err());
    }

    #[test]
    fn stdin_drops_trailing_newlines() {
        let read = |input: &str| body(vec![], input.as_bytes()).unwrap();
        assert_eq!(read("hi\n"), "hi");
        assert_eq!(read("a\n\nb\r\n\n\r\n"), "a\n\nb");
        assert_eq!(read("\n\r\n\n"), "");
        assert_eq!(read("hi\r"), "hi\r");
        assert_eq!(body(vec!["x\n".into()], &b""[..]).unwrap(), "x\n");
    }

    #[test]
    fn controls_are_escaped_only_on_a_terminal() {
        let raw = "a\x1b]0;t\x07b\tc\nd\x7f\u{9b}e\r\0é";
        assert_eq!(shown(raw, false), raw);
        assert_eq!(
            shown(raw, true),
            "a\\x1b]0;t\\x07b\tc\nd\\x7f\\u{9b}e\\x0d\\x00é"
        );
    }

    fn evil(notice: bool) -> Message {
        Message {
            via_channel: None,
            origin: None,
            firing: None,
            id: "m20".parse().unwrap(),
            from: "reviewer".parse().unwrap(),
            to: "@ada".parse().unwrap(),
            body: "ok\x1b[2J\n\tnext\x07".into(),
            reply_to: Some("m17".parse().unwrap()),
            also_answers: Vec::new(),
            blocker: false,
            fyi: false,
            notice,
            final_text: false,
            edits: None,
            withdrawn: false,
            images: Vec::new(),
            files: Vec::new(),
            at: 5,
            sent_at: None,
        }
    }

    #[test]
    fn history_and_answers_escape_on_a_terminal() {
        assert_eq!(
            entry(&evil(false), true),
            "m20  reviewer  ok\\x1b[2J  (reply to m17)\n    \tnext\\x07"
        );
        assert_eq!(
            entry(&evil(false), false),
            "m20  reviewer  ok\x1b[2J  (reply to m17)\n    \tnext\x07"
        );
        let sent = Sent {
            id: "m17".parse().unwrap(),
            to: "reviewer".into(),
            waiting: true,
            queued: None,
        };
        for (notice, tty, printed) in [
            (false, true, "reviewer: ok\\x1b[2J\n\tnext\\x07\n"),
            (false, false, "reviewer: ok\x1b[2J\n\tnext\x07\n"),
            (true, true, "ok\\x1b[2J\n\tnext\\x07\n"),
            (true, false, "ok\x1b[2J\n\tnext\x07\n"),
        ] {
            let mut out = Vec::new();
            let _ = answered(&mut out, &sent, Some(evil(notice)), tty).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), printed, "{notice} {tty}");
        }
    }

    #[test]
    fn quiet_parses_durations() {
        assert_eq!(quiet_for("90s"), Ok(Some(90_000)));
        assert_eq!(quiet_for("20m"), Ok(Some(1_200_000)));
        assert_eq!(quiet_for("1h"), Ok(Some(3_600_000)));
        assert_eq!(quiet_for("off"), Ok(None));
        for bad in [
            "",
            "s",
            "5",
            "5d",
            "-5s",
            "+5s",
            "1.5h",
            " 5s",
            "5 s",
            "OFF",
            "99999999999999999h",
        ] {
            assert_eq!(
                quiet_for(bad),
                Err(format!("bad duration '{bad}': use 90s, 20m or 1h")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn history_takes_at_most_two_addresses() {
        let with = |argv: &[&str]| match Cli::parse_args(argv).map(|c| c.command) {
            Ok(Command::History(h)) => Ok(h.with),
            Ok(other) => panic!("parsed as {other:?}"),
            Err(e) => Err(e),
        };
        assert!(with(&["atm", "history"]).unwrap().is_empty());
        assert_eq!(with(&["atm", "history", "a"]).unwrap(), ["a"]);
        assert_eq!(
            with(&["atm", "history", "a", "@b", "--last", "3"]).unwrap(),
            ["a", "@b"]
        );
        assert!(with(&["atm", "history", "a", "b", "c"]).is_err());
    }

    #[test]
    fn chat_names_built_ins_first_then_programs() {
        let part = |argv: &[&str]| match Cli::parse_args(argv.iter().copied()).map(|c| c.command) {
            Ok(Command::Chat { part }) => part,
            other => panic!("parsed as {other:?}"),
        };
        assert!(matches!(
            part(&["atm", "chat", "talk"]),
            Some(ChatPart::Talk { id: None })
        ));
        assert!(matches!(
            part(&["atm", "chat", "profile"]),
            Some(ChatPart::Profile)
        ));
        assert!(matches!(
            part(&["atm", "chat", "focus", "--follow", "--json"]),
            Some(ChatPart::Focus {
                id: None,
                follow: true,
                json: true
            })
        ));
        assert!(matches!(
            part(&["atm", "chat", "focus", "pi-1"]),
            Some(ChatPart::Focus {
                id: Some(_),
                follow: false,
                json: false
            })
        ));
        let Some(ChatPart::Other(args)) = part(&["atm", "chat", "diff", "--stat"]) else {
            panic!("not run by name")
        };
        assert_eq!(args, ["diff", "--stat"]);
        assert!(Cli::parse_args(["atm", "chat", "focus", "pi-1", "--follow"]).is_err());
    }

    /// The names `atm chat` keeps are checked against the commands, not kept by hand: a command added later,
    /// hidden or not, cannot take a name a pane of the owner's could still be offered under.
    #[test]
    fn every_chat_command_is_a_reserved_pane_name() {
        let mut cli = Cli::command();
        cli.build();
        let chat = cli.find_subcommand("chat").unwrap();
        let names: Vec<&str> = chat
            .get_subcommands()
            .flat_map(|c| std::iter::once(c.get_name()).chain(c.get_all_aliases()))
            .collect();
        for name in ["talk", "name-seat", "choose", "help"] {
            assert!(names.contains(&name), "{name} is not walked: {names:?}");
        }
        let free: Vec<&&str> = names
            .iter()
            .filter(|n| !chat::BUILT_IN.contains(n))
            .collect();
        assert!(free.is_empty(), "not in BUILT_IN: {free:?}");
        let stale: Vec<&&str> = chat::BUILT_IN
            .iter()
            .filter(|n| !names.contains(n))
            .collect();
        assert!(stale.is_empty(), "in BUILT_IN but no command: {stale:?}");
    }

    #[test]
    fn quiet_needs_its_argument_and_reply_is_gone() {
        assert!(Cli::parse_args(["atm", "quiet"]).is_err());
        assert!(Cli::parse_args(["atm", "reply", "m1", "hi"]).is_err());
        assert!(Cli::parse_args(["atm", "list", "x"]).is_err());
    }

    #[test]
    fn parse_start_with_seat_and_dir_explicit_flag() {
        let s = start(&["atm", "start", "--seat", "reviewer", "--dir", "/x"]);
        assert_eq!(s.seat.as_deref(), Some("reviewer"));
        assert!(s.id.is_none());
        assert_eq!(s.dir.as_deref(), Some(std::path::Path::new("/x")));
        assert!(start(&["atm", "start"]).seat.is_none());
        assert!(Cli::parse_args(["atm", "start", "--seat"]).is_err());
    }

    #[test]
    fn parse_list_default_and_all_and_me() {
        let all = |argv: &[&str]| match Cli::parse_args(argv).unwrap().command {
            Command::List { all, .. } => all,
            other => panic!("parsed as {other:?}"),
        };
        assert!(!all(&["atm", "list"]));
        assert!(all(&["atm", "list", "--all"]));
        assert!(all(&["atm", "list", "-a"]));
        assert!(matches!(
            Cli::parse_args(["atm", "me"]).unwrap().command,
            Command::Me
        ));
        assert!(Cli::parse_args(["atm", "me", "x"]).is_err());
    }

    fn seat(argv: &[&str]) -> SeatCommand {
        match Cli::parse_args(argv).unwrap().command {
            Command::Seat(s) => s,
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn parse_seat_new_update_show_list_rm_subcommands() {
        let SeatCommand::New(n) = seat(&[
            "atm",
            "seat",
            "new",
            "reviewer",
            "--summary",
            "Reviews PRs",
            "--responsibilities",
            "Owns review",
            "--harness",
            "claude",
            "--model",
            "opus",
            "--dir",
            "~/w",
            "--skill",
            "tdd",
            "--skill",
            "review",
            "--mcp",
            "github",
            "--manage",
            "-f",
            "r.toml",
        ]) else {
            panic!("not new")
        };
        assert_eq!(n.fields.name, "reviewer");
        assert_eq!(n.fields.summary.as_deref(), Some("Reviews PRs"));
        assert_eq!(n.fields.responsibilities.as_deref(), Some("Owns review"));
        assert_eq!(n.fields.harness.as_deref(), Some("claude"));
        assert_eq!(n.fields.model.as_deref(), Some("opus"));
        assert_eq!(n.fields.dir.as_deref(), Some(Path::new("~/w")));
        assert_eq!(n.fields.skills, ["tdd", "review"]);
        assert_eq!(n.fields.mcps, ["github"]);
        assert!(n.manage);
        assert_eq!(n.file.as_deref(), Some(Path::new("r.toml")));

        let SeatCommand::New(bare) = seat(&["atm", "seat", "new", "x"]) else {
            panic!("not new")
        };
        assert!(bare.fields.summary.is_none() && bare.fields.skills.is_empty() && !bare.manage);

        let SeatCommand::Update(u) = seat(&[
            "atm",
            "seat",
            "update",
            "reviewer",
            "--responsibilities-file",
            "r.md",
            "--no-manage",
        ]) else {
            panic!("not update")
        };
        assert_eq!(u.fields.name, "reviewer");
        assert_eq!(
            u.fields.responsibilities_file.as_deref(),
            Some(Path::new("r.md"))
        );
        assert!(u.no_manage && !u.manage);

        assert!(
            matches!(seat(&["atm", "seat", "show", "a"]), SeatCommand::Show { name, json: false } if name == "a")
        );
        assert!(
            matches!(seat(&["atm", "seat", "choices", "a"]), SeatCommand::Choices { name, json: false } if name == "a")
        );
        assert!(
            matches!(seat(&["atm", "seat", "choices", "a", "--json"]), SeatCommand::Choices { name, json: true } if name == "a")
        );
        assert!(matches!(seat(&["atm", "seat", "list"]), SeatCommand::List));
        assert!(
            matches!(seat(&["atm", "seat", "rm", "a"]), SeatCommand::Rm { name } if name == "a")
        );

        for bad in [
            &["atm", "seat"][..],
            &["atm", "seat", "new"],
            &["atm", "seat", "show"],
            &["atm", "seat", "choices"],
            &["atm", "seat", "rm"],
            &["atm", "seat", "list", "x"],
            &["atm", "seat", "update", "a", "--manage", "--no-manage"],
            &["atm", "seat", "update", "a", "--voice", "v", "--no-voice"],
            &[
                "atm",
                "seat",
                "new",
                "a",
                "--responsibilities",
                "t",
                "--responsibilities-file",
                "f",
            ],
            &["atm", "seat", "new", "a", "--no-manage"],
            &["atm", "seat", "update", "a", "-f", "x.toml"],
        ] {
            assert!(Cli::parse_args(bad).is_err(), "{bad:?}");
        }
    }

    fn view() -> SeatView {
        SeatView {
            name: "reviewer".into(),
            running: true,
            unboxed: false,
            summary: "Reviews\x1b[2J PRs\nfake  row".into(),
            responsibilities: "Owns review.\n\tTabbed\x07 line\n".into(),
            lead: None,
            section: None,
            voice: None,
            soul_bytes: Some(24),
            harness: Some("claude".into()),
            model: None,
            effort: None,
            dir: Some("/w".into()),
            manage: false,
            sandbox: atm_core::sandbox::SandboxConfig {
                ro: vec!["/a".into(), "/b".into()],
                offline: true,
                env: [("TOKEN".to_owned(), "secret".to_owned())].into(),
                ..Default::default()
            },
            skills: vec![
                ResolvedSkill {
                    name: "tdd".parse().unwrap(),
                    source: SkillSource::Baseline,
                    dir: "/s/tdd".into(),
                },
                ResolvedSkill {
                    name: "custom-skill".parse().unwrap(),
                    source: SkillSource::Local,
                    dir: "/s/e".into(),
                },
            ],
            mcps: vec![ResolvedMcp {
                name: "github".parse().unwrap(),
                source: McpSource::Shared,
                server: McpServer::Http {
                    url: "https://x".into(),
                    headers: [("Authorization".to_owned(), "secret".to_owned())].into(),
                },
            }],
        }
    }

    #[test]
    fn what_a_paired_daemon_says_cannot_add_a_row_or_move_the_cursor() {
        use atm_protocol::{PeerAgent, PeerEntry};
        let peers = PeerListResult {
            off: None,
            door: None,
            peers: vec![
                PeerEntry {
                    queue: None,
                    name: "south".into(),
                    state: PeerState::Answered {
                        agents: vec![
                            PeerAgent {
                                id: "builder".into(),
                                summary: "Builds\x1b[2J\nfake@south  running".into(),
                            },
                            PeerAgent {
                                id: "qa".into(),
                                summary: String::new(),
                            },
                        ],
                    },
                },
                PeerEntry {
                    queue: None,
                    name: "east".into(),
                    state: PeerState::Unreachable { since: 0 },
                },
                PeerEntry {
                    queue: None,
                    name: "west".into(),
                    state: PeerState::Refused {
                        since: 0,
                        reason: None,
                    },
                },
                PeerEntry {
                    queue: None,
                    name: "far".into(),
                    state: PeerState::Off {
                        reason: "its key file is missing".into(),
                    },
                },
            ],
        };
        assert_eq!(
            peer_lines(&peers, &jiff::tz::TimeZone::UTC, true),
            [
                "builder@south  running  Builds\\x1b[2J\\x0afake@south  running",
                "qa@south       running",
                "east: unreachable since 00:00",
                "west: refused (check the key, the names and the address on both sides)",
                "far: off (its key file is missing)",
            ]
        );
        assert!(federation_lines(&peers).is_empty());
        let refused = PeerListResult {
            off: Some("two peers share one key".into()),
            ..PeerListResult::default()
        };
        assert_eq!(
            federation_lines(&refused),
            ["federation: off (two peers share one key)"]
        );
        assert!(peer_lines(&PeerListResult::default(), &jiff::tz::TimeZone::UTC, true).is_empty());
        assert!(peer_json(&PeerListResult::default()).is_empty());
    }

    #[test]
    fn a_switched_off_link_is_shown_even_with_an_older_delivery_hold() {
        let peers = PeerListResult {
            peers: [
                (
                    "south",
                    PeerState::Off {
                        reason: "it was switched off by the owner".into(),
                    },
                ),
                (
                    "east",
                    PeerState::Refused {
                        since: 0,
                        reason: Some("it has switched this link off".into()),
                    },
                ),
            ]
            .into_iter()
            .map(|(name, state)| atm_protocol::PeerEntry {
                name: name.into(),
                state,
                queue: Some(atm_protocol::PeerQueue {
                    waiting: 1,
                    held: Some(PeerHold::Unreachable { since: 0 }),
                }),
            })
            .collect(),
            ..PeerListResult::default()
        };
        assert_eq!(
            peer_lines(&peers, &jiff::tz::TimeZone::UTC, false),
            [
                "south: off (it was switched off by the owner), 1 message waiting",
                "east: refused (it has switched this link off), 1 message waiting",
            ]
        );
    }

    #[test]
    fn list_me_and_seat_show_escape_control_chars_on_tty() {
        let entries = [
            ListEntry {
                id: "reviewer".into(),
                running: true,
                seat: true,
                summary: "Reviews\x1b[2J\nx".into(),
            },
            ListEntry {
                id: "claude-1".into(),
                running: true,
                seat: false,
                summary: String::new(),
            },
            ListEntry {
                id: "w".into(),
                running: false,
                seat: true,
                summary: "Writes".into(),
            },
        ];
        assert_eq!(
            list_lines(&entries, true),
            "reviewer  running  Reviews\\x1b[2J\\x0ax\nclaude-1  running\nw         stopped  Writes"
        );
        assert_eq!(
            list_lines(&entries, false),
            "reviewer  running  Reviews\x1b[2J\nx\nclaude-1  running\nw         stopped  Writes"
        );

        let shown = seat_lines(&view(), true);
        assert_eq!(
            shown,
            "reviewer  running\n\
             summary: Reviews\\x1b[2J PRs\\x0afake  row\n\
             harness: claude\n\
             dir: /w\n\
             manage: false\n\
             sandbox: ro /a, /b; offline; env TOKEN\n\
             skills:\n  \
               tdd           baseline\n  \
               custom-skill  local\n\
             mcps:\n  \
               github  shared\n\
             soul: present (24 bytes)\n\
             responsibilities:\n  \
               Owns review.\n  \
               \tTabbed\\x07 line"
        );
        assert!(!shown.contains("secret") && !shown.contains("https://x"));
        assert!(seat_lines(&view(), false).contains("summary: Reviews\x1b[2J PRs\nfake  row"));

        let choices = [
            SeatChoice {
                kind: ChoiceKind::Skill,
                name: "review".into(),
                description: "Checks\x1b[2J\nfake".into(),
                source: ChoiceSource::Library,
                current: true,
            },
            SeatChoice {
                kind: ChoiceKind::Effort,
                name: "high".into(),
                description: String::new(),
                source: ChoiceSource::Harness,
                current: false,
            },
        ];
        assert_eq!(
            seat_choices_lines(&choices, true),
            "* skill   review  library  Checks\\x1b[2J\\x0afake\n  effort  high    harness"
        );

        let me = |m: MeResult, tty| me_lines(&m, tty);
        assert_eq!(
            me(
                MeResult::Person {
                    address: "@ada".into(),
                    unboxed: false,
                },
                true
            ),
            "@ada"
        );
        assert_eq!(
            me(
                MeResult::Agent {
                    id: "claude-1".into(),
                    unboxed: false,
                    context: None,
                },
                true
            ),
            "claude-1 (ephemeral)"
        );
        let seated = me(
            MeResult::Seat {
                view: view(),
                context: None,
                soul_path: Some("/n/soul\x1b.md".into()),
                notes_dir: "/n\x1b".into(),
                handover_path: "/n/handover.md".into(),
                local_skills_dir: "/k".into(),
                schedules: Vec::new(),
            },
            true,
        );
        assert!(seated.starts_with(&seat_lines(&view(), true)));
        assert!(
            seated.contains("\nsoul path: /n/soul\\x1b.md (edits take effect at the next start)\n")
        );
        assert!(seated.ends_with("\nnotes: /n\\x1b\nhandover: /n/handover.md\nlocal skills: /k"));
    }

    fn schedule_add(argv: &[&str]) -> Result<ScheduleAddParams, String> {
        match Cli::parse_args(argv).map_err(|e| e.to_string())?.command {
            Command::Schedule(ScheduleCommand::Add(a)) => schedule_add_params(a),
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn schedule_add_help_explains_what_a_boxed_check_can_run() {
        let help = Cli::parse_args(["atm", "schedule", "add", "--help"]).unwrap_err();
        assert_eq!(help.kind(), ClapErrorKind::DisplayHelp);
        let text = help.to_string();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            text.contains("atm me and atm list (local entries only)"),
            "{text}"
        );
        assert!(
            text.contains("atm usage if the seat has manage enabled"),
            "{text}"
        );
        assert!(text.contains("refuses all other ATM requests"), "{text}");
    }

    #[test]
    fn schedule_add_takes_seat_then_text_and_exactly_one_when() {
        let p = schedule_add(&[
            "atm", "schedule", "add", "--for", "@d", "--in", "2m", "check",
        ])
        .unwrap();
        assert_eq!(
            (p.seat, p.for_.as_deref(), p.text.as_str()),
            (None, Some("@d"), "check")
        );
        assert!(matches!(p.when, WhenText::In(ref s) if s == "2m"));
        assert!(!p.say);
        let p = schedule_add(&[
            "atm",
            "schedule",
            "add",
            "assistant",
            "--cron",
            "0 7 * * *",
            "--tz",
            "Europe/London",
            "--say",
            "--check",
            "sh checks/new-prs.sh",
            "brief",
        ])
        .unwrap();
        assert_eq!(p.seat.as_deref(), Some("assistant"));
        assert_eq!(p.check.as_deref(), Some("sh checks/new-prs.sh"));
        assert_eq!(p.tz.as_deref(), Some("Europe/London"));
        assert!(matches!(p.when, WhenText::Cron(ref s) if s == "0 7 * * *"));
        assert!(p.say);
        assert!(
            schedule_add(&["atm", "schedule", "add", "x"]).is_err(),
            "no when"
        );
        assert!(
            schedule_add(&["atm", "schedule", "add", "--in", "1m", "--at", "19:00", "x"]).is_err()
        );
        let unquoted = schedule_add(&[
            "atm", "schedule", "add", "--in", "1m", "check", "the", "oven",
        ]);
        assert!(unquoted.is_err(), "the text is one argument");
    }

    #[test]
    fn trace_end_shows_only_reported_counters() {
        let mut end = atm_protocol::TurnEnd {
            turn: 2,
            at: 0,
            how: Ended::Answered,
            usage: None,
        };
        let bare = trace_text("reviewer", &TraceLine::Ended(end.clone())).unwrap();
        assert!(bare.ends_with(": answered"));
        end.usage = Some(TurnUsage {
            calls: Some(1),
            sub_tokens: Some(48_000),
            input: Some(1_200),
            cache_read: Some(212_000),
            output: Some(900),
            context: Some(131_000),
            cost: Some(0.31),
            ..TurnUsage::default()
        });
        assert_eq!(
            trace_text("reviewer", &TraceLine::Ended(end)).unwrap(),
            format!("{bare} · 1 call · in 1.2k, cached 212k, out 900, subagents 48k, context 131k · $0.31")
        );
    }

    #[test]
    fn a_schedule_on_one_line() {
        let view = ScheduleView {
            id: "s3".into(),
            seat: "assistant".into(),
            for_: "@ada".parse().unwrap(),
            set_by: "assistant".parse().unwrap(),
            when: atm_core::schedule::When::Cron("0 7 * * *".into()),
            tz: "UTC".into(),
            text: "Morning brief".into(),
            check: None,
            say: false,
            paused: true,
            next: Some(1_796_454_000_000),
            occurrence: Some(atm_protocol::Occurrence {
                due: 1_796_367_600_000,
                told: false,
                status: Status::Failed {
                    why: "boom".into(),
                    late_ms: 125_000,
                },
                cost: None,
            }),
            words: "every day 07:00".into(),
        };
        let now = 1_796_400_000_000;
        assert_eq!(
            schedule_line(&view, now, false),
            "s3  assistant  for @ada  every day 07:00 (UTC)  paused  next 5 Dec 07:00  last 4 Dec 07:00 failed \
             (boom), 2 minutes late  \"Morning brief\""
        );
        let mut completed = view.clone();
        completed.occurrence = Some(atm_protocol::Occurrence {
            due: 1_796_367_600_000,
            told: false,
            status: Status::Done { late_ms: 0 },
            cost: Some(0.42),
        });
        assert!(schedule_line(&completed, now, false)
            .ends_with("last 4 Dec 07:00 ok, $0.42  \"Morning brief\""));
        let said = ScheduleView {
            say: true,
            paused: false,
            occurrence: Some(atm_protocol::Occurrence {
                due: 1_796_367_600_000,
                told: false,
                status: Status::Done { late_ms: 0 },
                cost: None,
            }),
            ..view.clone()
        };
        assert_eq!(
            schedule_line(&said, now, false),
            "s3  assistant  for @ada  every day 07:00 (UTC)  next 5 Dec 07:00  last 4 Dec 07:00 ok  says \"Morning brief\""
        );
        let quiet = ScheduleView {
            check: Some("checks/new-prs.sh".into()),
            occurrence: said.occurrence.clone().map(|o| atm_protocol::Occurrence {
                status: Status::Quiet,
                ..o
            }),
            ..said
        };
        assert!(schedule_line(&quiet, now, false)
            .ends_with("last 4 Dec 07:00 quiet  if `checks/new-prs.sh`  says \"Morning brief\""));
        // Open: its try, and no lateness until it ends.
        let open = ScheduleView {
            paused: false,
            next: None,
            occurrence: Some(atm_protocol::Occurrence {
                due: 1_796_367_600_000,
                told: true,
                status: Status::ToRetry {
                    attempt: atm_protocol::Try {
                        number: 2,
                        message: "m40".parse().unwrap(),
                    },
                    at: 1_796_367_900_000,
                    late_ms: 0,
                },
                cost: None,
            }),
            ..view
        };
        assert_eq!(
            schedule_line(&open, now, false),
            "s3  assistant  for @ada  every day 07:00 (UTC)  firing 4 Dec 07:00, try 2  \"Morning brief\""
        );
        let resumed = Resumed {
            resumed: vec!["s1".into(), "s2".into()],
            fired: vec!["s2".into()],
        };
        assert_eq!(
            resumed_lines(&resumed),
            "resumed s1, s2\ns2 was due while paused and fires now, late"
        );
        let stop = atm_protocol::StopSchedules {
            count: 2,
            next: 1_796_454_000_000,
            tz: "UTC".into(),
        };
        assert_eq!(
            stop_schedules_line("assistant", &stop, now),
            "assistant has 2 live schedules; the next is due 5 Dec 07:00 (UTC) and atmd will start assistant for \
             it (atm schedule pause assistant prevents that)"
        );
    }
}
