//! What every part shares: the agents and the selected one, the mode, the last row, the `:` line, the overlays (key
//! help, a pane to open, a command's output), and the frame around a part's body. Pure but for drawing: keys and
//! the daemon's updates come in, effects (requests, focus changes, layout actions) go out to the runner. Every part
//! shares this one key map, so a key means the same thing wherever it applies; what a key does in one part alone
//! (moving, Enter, writing), its state and its body are that part's own.

use super::agents::{self, Agents, HitRows};
use super::choices::Setting;
use super::command::{complete, parse};
use super::copy::{self, Cut, Selection};
use super::feed::{Shown, Stream, Update};
use super::links::Link;
use super::name_popup::invalid_seat_name_hint;
use super::profile::{self, Profile};
use super::seat_create::{Proposal, Source};
use super::seat_edit::Outcome;
use super::talk::{self, MessageRows, Talk};
use super::text::{clean, fit, now_ms, width, wrap};
use super::tmux::TalkRequest;
use super::trace::{self, Trace};
use super::usage::Usage;
use atm_core::id::{MessageId, SeatName};
use atm_protocol::{AgentStatus, SendParams, StopResult, Work};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::collections::BTreeMap;

/// A `:` command still running after this long opens its output, so it can be seen and stopped.
const SHOW_RUNNING_AFTER_MS: u64 = 1_000;
/// The most output lines a `:` command keeps; older ones go.
const OUTPUT_LINES: usize = 5_000;
/// The rows of conversation one notch of the mouse wheel scrolls.
const WHEEL_ROWS: isize = 3;
/// Mirrors the daemon's section name limit. The daemon still validates the name.
const SECTION_NAME_CHARS: usize = 40;
/// A part with no keys of its own to list after the shared ones.
const NO_KEYS: &[(&str, &str)] = &[];
/// A second Space in this window means the key is repeating, not a second tap.
const HOLD_DETECT_MS: u64 = 1_000;
/// A held Space has been let go after this gap. Also used to ignore trailing repeats on return.
const HOLD_RELEASE_MS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Agents,
    Talk,
    Trace,
    Profile,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Agents => "agents",
            Kind::Talk => "talk",
            Kind::Trace => "trace",
            Kind::Profile => "profile",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recording {
    since: u64,
    held: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Jump(String),
    Search(String),
    RenameSection {
        head: String,
        text: String,
    },
    NamingSeat(u64, Box<Source>),
    NameSeat {
        source: Box<Source>,
        text: String,
        invalid: bool,
    },
    LoadSeat(u64),
    ConfirmSeat(Box<Proposal>),
    /// Quick chat keeps the keys; named creation has no text.
    CreatingSeat(Option<String>),
    /// The start was accepted; wait for the new name in the live status before selecting it.
    FinishingSeat(SeatName, Option<String>),
    /// A picker (a seat's model or effort, or its skills and MCP servers) is being read or is open in its
    /// popup; its result ends this.
    Choosing,
    Help,
    /// The subscription usage sheet, over the agents list.
    Usage,
    /// Typing a `:` command.
    Command(String),
    /// A `:` command's output, over the part's body.
    Output,
    /// Choosing a pane of his own to open: the names found, and the one selected.
    Pick(Vec<String>, usize),
    /// Confirm these exact agent IDs, even if the list changes while asking.
    ConfirmStop(Vec<String>),
    /// Recording first, then waiting for the final transcription.
    Dictate {
        id: u64,
        recording: Option<Recording>,
    },
}

impl Mode {
    /// True while this mode covers the part's body with an overlay or a tmux popup.
    pub(super) fn covers_body(&self) -> bool {
        match self {
            Self::Help
            | Self::Usage
            | Self::Pick(..)
            | Self::ConfirmSeat(..)
            | Self::Output
            | Self::NamingSeat(..)
            | Self::CreatingSeat(_)
            | Self::Choosing => true,
            Self::Normal
            | Self::Insert
            | Self::Jump(_)
            | Self::Search(_)
            | Self::RenameSection { .. }
            | Self::NameSeat { .. }
            | Self::LoadSeat(_)
            | Self::FinishingSeat(..)
            | Self::Command(_)
            | Self::ConfirmStop(_)
            | Self::Dictate { .. } => false,
        }
    }
}

/// A command from the `:` line and what it printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub run: u64,
    pub line: String,
    /// Each line, and whether it came from the error output.
    pub output: Vec<(String, bool)>,
    /// `None` while it runs; `Err` says how it ended when not well.
    pub ended: Option<Result<(), String>>,
    started: Option<u64>,
    /// Rows scrolled up from the newest.
    pub scroll: usize,
}

/// What a key or an update asks the runner to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Select this agent: the window's focus in tmux, the part's own outside it.
    Focus(String),
    Interrupt(String),
    StopAgent(String),
    RenameSection {
        head: String,
        text: String,
    },
    EditSeat(SeatName),
    NamePopup(u64, String),
    /// List what this seat can be given, let him pick in a popup, and save the pick. `harness` is what its
    /// agent runs on, for the popup's title.
    Choose {
        seat: SeatName,
        setting: Setting,
        harness: Option<String>,
    },
    /// List this seat's skills and MCP servers, let him tick them in a popup, and save the lists he changed.
    ChooseSkills(SeatName),
    LoadSeat(u64, SeatName, Box<Source>),
    CreateSeat(Box<Proposal>, bool),
    CreateQuickSeat,
    GoQuickTalk,
    BriefNewSeat(SeatName),
    ReadUsage,
    /// Send the snapshot for this agent's draft (even if the recipient is inferred from a reply).
    Send(String, SendParams),
    /// Read the clipboard's picture, for the draft to this agent.
    Picture(String),
    StartDictation(u64),
    KeepDictation(u64),
    DropDictation(u64),
    /// Put this text on the clipboard.
    Copy(String),
    Seen(String, String),
    /// A tool result's body: agent, step, and what the trace shows.
    Body(String, u64, Shown),
    /// The turn before one: agent, that turn, and what the trace shows.
    Earlier(String, u64, Shown),
    ToggleTrace,
    ToggleProfile,
    SecondTalk(String),
    DefaultLayout,
    /// Move the cursor to the talk pane, in insert mode if asked.
    GoTalk {
        insert: bool,
    },
    /// Run this atm with these arguments, as `:` command number `.0`.
    Run(u64, Vec<String>),
    /// Stop the `:` command still running.
    Stop,
    /// List the panes of his own that can be opened (`atm-chat-NAME` on PATH).
    ListPanes,
    /// Open `atm-chat-NAME` in a new pane of the window.
    OpenPane(String),
    /// Quit all built-in chat parts in this window, or just this part outside tmux.
    QuitChat,
    Quit,
}

/// What every part holds, whichever it is.
pub struct Common {
    pub pinned: Option<String>,
    /// The selected agent: the window's in tmux, the part's own outside it.
    pub focus: Option<String>,
    pub in_tmux: bool,
    /// The part's window is the active window of an attached session (always true outside tmux).
    pub shown: bool,
    /// The terminal has input focus, independent of the agent selected or whether the pane is visible.
    pub terminal_focused: bool,
    pub agents: Vec<AgentStatus>,
    pub section_names: BTreeMap<String, String>,
    /// Why the daemon cannot be reached, while it cannot.
    pub lost: Option<String>,
    pub mode: Mode,
    pub said: Option<Result<String, String>>,
    /// What the start said, until the first agent is shown.
    pub at_start: Option<String>,
    /// Rows the body had at the last draw, for half-page moves.
    pub height: usize,
}

impl Common {
    /// The agent this part shows: its pin, else the focus.
    pub fn agent(&self) -> Option<&str> {
        self.pinned
            .as_deref()
            .or(self.focus.as_deref())
            .filter(|id| atm_core::registry::valid_id(id))
    }

    pub fn status(&self) -> Option<&AgentStatus> {
        let id = self.agent()?;
        self.agents.iter().find(|a| a.id == id)
    }

    pub fn say(&mut self, text: impl Into<String>) {
        self.said = Some(Err(text.into()));
    }

    pub fn needs_tmux(&mut self, effect: Effect) -> Vec<Effect> {
        if self.in_tmux {
            vec![effect]
        } else {
            self.say("layout actions need tmux");
            Vec::new()
        }
    }

    /// The first agent whose id starts with `text`, else the first that contains it.
    pub fn jump_match(&self, text: &str) -> Option<String> {
        let ids = || self.agents.iter().map(|a| a.id.as_str());
        ids()
            .find(|id| id.starts_with(text))
            .or_else(|| ids().find(|id| id.contains(text)))
            .map(str::to_owned)
    }

    /// The agent `step` places from the current one in the list, wrapping round.
    fn neighbour(&self, step: isize) -> Option<String> {
        let count = self.agents.len() as isize;
        if count == 0 {
            return None;
        }
        let current = self
            .focus
            .as_ref()
            .and_then(|f| self.agents.iter().position(|a| &a.id == f));
        let next = match current {
            Some(at) => (at as isize + step).rem_euclid(count),
            None => 0,
        };
        self.agents.get(next as usize).map(|a| a.id.clone())
    }
}

/// The part's own state.
pub enum Part {
    Agents(Agents),
    Talk(Box<Talk>),
    Trace(Trace),
    Profile(Profile),
}

impl Part {
    pub fn kind(&self) -> Kind {
        match self {
            Part::Agents(_) => Kind::Agents,
            Part::Talk(_) => Kind::Talk,
            Part::Trace(_) => Kind::Trace,
            Part::Profile(_) => Kind::Profile,
        }
    }
}

/// Progress and the final notice for one confirmed stop request (one or several agents).
struct Stopping {
    remaining: usize,
    stopped: usize,
    single: Option<String>,
    failure: Option<String>,
    schedules: Option<String>,
}

impl Stopping {
    fn answered(&mut self, result: Result<StopResult, String>) {
        if self.remaining == 0 {
            return;
        }
        self.remaining -= 1;
        match result {
            Ok(reply) => {
                self.stopped += 1;
                if let Some(schedules) = reply.schedules.filter(|_| self.schedules.is_none()) {
                    self.schedules =
                        Some(crate::stop::schedules_line(&reply.id, &schedules, now_ms()));
                }
            }
            Err(why) => {
                self.failure.get_or_insert(why);
            }
        }
    }

    fn notice(&self, room: usize) -> (String, Style) {
        if self.remaining > 0 {
            return ("stopping…".into(), DIM);
        }
        let (mut text, style) = match &self.failure {
            Some(why) if self.stopped == 0 => (why.clone(), RED),
            Some(why) => (format!("{} stopped; {why}", self.stopped), RED),
            None => match &self.single {
                Some(id) => (format!("{id} stopped"), GREEN),
                None => (format!("{} stopped", self.stopped), GREEN),
            },
        };
        if let Some(schedules) = &self.schedules {
            if width(&text) + 2 + width(schedules) <= room {
                text.push_str("; ");
                text.push_str(schedules);
            }
        }
        (text, style)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TalkHit {
    Message(MessageId),
    Draft,
}

struct TalkPress {
    at: Position,
    // Only plain presses can click; even a drag in the same cell rules it out.
    target: Option<TalkHit>,
}

pub struct App {
    pub common: Common,
    pub part: Part,
    // the `:` line
    /// Subcommand names, for Tab.
    pub commands: Vec<String>,
    history: Vec<String>,
    recall: Option<usize>,
    runs: u64,
    pub ran: Option<Ran>,
    /// Agents under the rows of the last frame, when the list was drawn.
    agent_hits: Option<HitRows>,
    message_rows: MessageRows,
    draft_area: Rect,
    talk_press: Option<TalkPress>,
    /// The web links in the frame drawn last.
    links: Vec<Link>,
    /// What of the frame drawn last is text to copy, and its cells.
    cuts: Vec<Cut>,
    screen: Vec<copy::Row>,
    /// The drag under way, or the one just copied, shown until the next key or click.
    selection: Option<Selection>,
    /// The number typed before the key being handled, as the 3 of `3j`: a moving action repeats that often.
    pub(super) count: Option<usize>,
    /// `c` or `d` waiting for its second key.
    pub(super) prefix: Option<char>,
    stopping: Option<Stopping>,
    update_baseline: bool,
    last_update: Option<(String, Option<String>)>,
    /// The Talk footer keeps a new result until its next normal-mode key.
    pub(super) show_update: bool,
    seat_editing: bool,
    seat_requests: u64,
    usage: Usage,
    /// The key help's first row shown.
    help_top: usize,
    /// The largest `help_top` at the last draw: the help's rows the body had no room for, 0 when it fits.
    pub(super) help_last: usize,
    /// Distinguishes a fresh dictation from a late result after Escape.
    dictations: u64,
    /// The draft the transcript went into, when its box was not opened.
    dictated_for: Option<String>,
    /// Most recent plain Space in this talk part, even if the current mode ignores it.
    last_space: Option<u64>,
}

impl App {
    pub fn new(kind: Kind, pinned: Option<String>, in_tmux: bool) -> App {
        App {
            common: Common {
                pinned,
                focus: None,
                in_tmux,
                shown: true,
                terminal_focused: true,
                agents: Vec::new(),
                section_names: BTreeMap::new(),
                lost: None,
                mode: Mode::Normal,
                said: None,
                at_start: None,
                height: 20,
            },
            part: match kind {
                Kind::Agents => Part::Agents(Agents),
                Kind::Talk => Part::Talk(Box::default()),
                Kind::Trace => Part::Trace(Trace::default()),
                Kind::Profile => Part::Profile(Profile::default()),
            },
            commands: Vec::new(),
            history: Vec::new(),
            recall: None,
            runs: 0,
            ran: None,
            agent_hits: None,
            message_rows: MessageRows::default(),
            draft_area: Rect::default(),
            talk_press: None,
            links: Vec::new(),
            cuts: Vec::new(),
            screen: Vec::new(),
            selection: None,
            count: None,
            prefix: None,
            stopping: None,
            update_baseline: false,
            last_update: None,
            show_update: false,
            seat_editing: false,
            seat_requests: 0,
            usage: Usage::default(),
            help_top: 0,
            help_last: 0,
            dictations: 0,
            dictated_for: None,
            last_space: None,
        }
    }

    pub fn kind(&self) -> Kind {
        self.part.kind()
    }

    /// The streams this part needs open for its agent.
    pub fn streams(&self) -> Vec<Stream> {
        let mut streams = vec![Stream::Status];
        match (&self.part, self.common.agent()) {
            (Part::Talk(t), Some(id)) => streams.push(Stream::History(id.to_owned(), t.last())),
            (Part::Trace(_), Some(id)) => streams.push(Stream::Trace(id.to_owned())),
            _ => {}
        }
        streams
    }

    /// Says why the start could not do all it was asked. That is about no agent, so it is said again when the
    /// first agent is shown, a moment after the start, and then goes like anything else said.
    pub fn say_at_start(&mut self, why: String) {
        self.common.say(why.clone());
        self.common.at_start = Some(why);
    }

    /// Says what a layout action left for this part to say, because the keyboard came here. With no agent shown
    /// yet that is said as at the start, so it outlasts the first one's arrival.
    pub fn told(&mut self, why: String) {
        if self.common.agent().is_some() {
            self.common.say(why);
        } else {
            self.say_at_start(why);
        }
    }

    /// The part now shows another agent: what it held for the last one goes (its draft stays), and so does what the
    /// last action said, which was about that one.
    pub fn switched(&mut self) {
        self.common.said = self.common.at_start.take().map(Err);
        if matches!(self.common.mode, Mode::Search(_)) {
            self.common.mode = Mode::Normal;
        }
        self.clear_dictation_notice();
        self.unselect();
        match &mut self.part {
            Part::Agents(_) => {}
            Part::Talk(t) => t.switched(),
            Part::Trace(t) => t.switched(),
            Part::Profile(p) => p.switched(),
        }
    }

    pub fn update(&mut self, update: Update) -> Vec<Effect> {
        match update {
            Update::Status(line) => {
                if matches!(self.part, Part::Talk(_)) {
                    let result = line.last_update.map(|text| (text, line.last_update_run));
                    if result.is_some() && result != self.last_update {
                        self.show_update = self.update_baseline;
                        self.last_update = result;
                    }
                    self.update_baseline = true;
                }
                // The order of the list is the order every part moves through the agents in.
                let previous =
                    std::mem::replace(&mut self.common.agents, agents::arrange(line.agents));
                self.common.section_names = line.section_names;
                self.common.lost = None;
                if let Part::Agents(list) = &self.part {
                    let neighbors = if self.stopping.is_some() {
                        previous.as_slice()
                    } else {
                        &[]
                    };
                    if let Some(id) = list.keep_selected(&self.common, neighbors) {
                        // Other status lines can arrive before the runner carries out Focus.
                        self.common.focus = Some(id.clone());
                        return vec![Effect::Focus(id)];
                    }
                }
            }
            Update::Lost(why) => {
                self.common.lost = Some(why);
                if let Part::Talk(t) = &mut self.part {
                    t.connection_lost();
                }
            }
            Update::Said(said) => self.common.said = Some(said),
            Update::Usage(answer) => self.usage = Usage::Answered(answer),
            Update::SeatEdited(name, result) => {
                self.seat_editing = false;
                if let (Ok(Outcome::Saved), true, Part::Profile(profile)) = (
                    &result,
                    self.common.agent() == Some(name.as_str()),
                    &mut self.part,
                ) {
                    profile.reread();
                }
                self.common.said = Some(result.map(|done| done.notice().into()));
            }
            Update::SeatNamed(request, result) => return self.seat_named(request, result),
            Update::SeatChosen(result) => {
                // Only the picker's own mode ends with it: it may have closed over another by now.
                if self.common.mode == Mode::Choosing {
                    self.common.mode = Mode::Normal;
                }
                // What the profile shows of the seat may have changed.
                if let (Ok(Some(_)), Part::Profile(profile)) = (&result, &mut self.part) {
                    profile.reread();
                }
                // The words name their seat: the chat may show another agent by now.
                if let Some(said) = result.transpose() {
                    self.common.said = Some(said);
                }
            }
            Update::SeatDefaults(request, result) => {
                if self.common.mode == Mode::LoadSeat(request) {
                    match result {
                        Ok(proposal) => self.common.mode = Mode::ConfirmSeat(proposal),
                        Err(why) => {
                            self.common.mode = Mode::Normal;
                            self.common.say(why);
                        }
                    }
                }
            }
            Update::SeatCreated(result) => {
                let kept = match std::mem::replace(&mut self.common.mode, Mode::Normal) {
                    Mode::CreatingSeat(kept) => kept,
                    _ => None,
                };
                match result {
                    Ok(Some(name)) => self.common.mode = Mode::FinishingSeat(name, kept),
                    Ok(None) => self.common.said = Some(Ok("creation cancelled".into())),
                    Err(why) => self.common.say(why),
                }
            }
            Update::AgentStopped(result) => {
                if let Some(batch) = &mut self.stopping {
                    batch.answered(result);
                }
            }
            Update::Sent(agent, result) => {
                let refused_edit = match &mut self.part {
                    Part::Talk(t) => t.finish_send(&self.common, &agent, result.is_ok()),
                    _ => false,
                };
                self.common.said = Some(result.map_err(|why| {
                    let why = match refused_edit {
                        true => format!("{why}; Enter sends it as a new one"),
                        false => why,
                    };
                    if self.common.agent() == Some(&agent) {
                        why
                    } else {
                        format!("{agent}: {why}")
                    }
                }));
            }
            Update::Picture(agent, Ok(picture)) => self.track_emoji(|app| {
                if let Part::Talk(t) = &mut app.part {
                    t.attach(&mut app.common, &agent, picture);
                }
            }),
            Update::Picture(_, Err(why)) => self.common.said = Some(Err(why)),
            Update::Transcribing(id) => {
                if let Mode::Dictate {
                    id: current,
                    recording,
                    ..
                } = &mut self.common.mode
                {
                    if id == *current {
                        *recording = None;
                    }
                }
            }
            Update::DictationPreview(id, text) => {
                if matches!(&self.common.mode, Mode::Dictate { id: current, recording: Some(_) } if id == *current)
                {
                    if let Part::Talk(t) = &mut self.part {
                        t.dictation_preview(text);
                    }
                }
            }
            Update::Dictated(id, result) => {
                if matches!(&self.common.mode, Mode::Dictate { id: current, .. } if id == *current)
                {
                    self.common.mode = Mode::Normal;
                    if let Part::Talk(t) = &mut self.part {
                        self.dictated_for = t.finish_dictation(&mut self.common, result);
                    }
                }
            }
            Update::NotSeen(id, up_to, why) => {
                self.common.said = Some(Err(why.clone()));
                if let Part::Talk(t) = &mut self.part {
                    t.update(&mut self.common, Update::NotSeen(id, up_to, why));
                }
            }
            Update::Output(run, line, err) => {
                if let Some(ran) = self.ran.as_mut().filter(|r| r.run == run) {
                    ran.output.push((line, err));
                    if ran.output.len() > OUTPUT_LINES {
                        let over = ran.output.len() - OUTPUT_LINES;
                        ran.output.drain(..over);
                    }
                }
            }
            Update::Ran(run, ended) => {
                if let Some(ran) = self.ran.as_mut().filter(|r| r.run == run) {
                    ran.ended = Some(ended.clone());
                    // One line or none goes to the last row, unless the output is already open.
                    if self.common.mode != Mode::Output && ran.output.len() <= 1 {
                        let said = match (ended, ran.output.first()) {
                            (Ok(()), Some((line, _))) => Ok(line.clone()),
                            (Ok(()), None) => Ok(format!(":{} done", ran.line)),
                            (Err(_), Some((line, _))) => Err(line.clone()),
                            (Err(how), None) => Err(format!(":{}: {how}", ran.line)),
                        };
                        self.common.said = Some(said);
                        self.ran = None;
                    }
                }
            }
            // The rest is a part's own.
            update => match &mut self.part {
                Part::Agents(_) => {}
                Part::Talk(t) => t.update(&mut self.common, update),
                Part::Trace(t) => t.update(&self.common, update),
                Part::Profile(p) => p.update(update),
            },
        }
        Vec::new()
    }

    /// Called on every pass of the loop: opens a `:` command's output when there is more to see, and lets a talk
    /// pane mark its newest message seen.
    pub fn tick(&mut self, now: u64) -> Vec<Effect> {
        if let Some(ran) = &mut self.ran {
            let started = *ran.started.get_or_insert(now);
            let long = ran.ended.is_none() && now.saturating_sub(started) >= SHOW_RUNNING_AFTER_MS;
            if self.common.mode == Mode::Normal && (ran.output.len() > 1 || long) {
                self.common.mode = Mode::Output;
            }
        }
        let mut effects = match &mut self.part {
            Part::Talk(t) => t.tick(&self.common, now),
            _ => Vec::new(),
        };
        if self.held_space_left(now) == Some(0) {
            effects.extend(self.keep_dictation());
        }
        if let Mode::FinishingSeat(name, None) = &self.common.mode {
            if self.common.agents.iter().any(|a| a.id == name.as_str()) {
                effects.push(Effect::BriefNewSeat(name.clone()));
                self.common.mode = Mode::Normal;
            }
        }
        effects
    }

    // ---- actions (goal 30): each one named, callable without a key; keys.rs says which key calls which ----

    // About an agent: carried out by the daemon or by asking tmux.

    /// The next agent in the list, wrapping round.
    pub fn agent_next(&mut self) -> Vec<Effect> {
        self.change_agent(1)
    }

    /// The previous agent in the list, wrapping round.
    pub fn agent_prev(&mut self) -> Vec<Effect> {
        self.change_agent(-1)
    }

    /// The next (or previous) blocked or unread agent, skipping the window's selected agent.
    pub fn agent_needing_you(&mut self, backwards: bool) -> Vec<Effect> {
        let selected = self.common.focus.as_deref();
        let all = &self.common.agents;
        let at = all
            .iter()
            .position(|a| Some(a.id.as_str()) == selected)
            .unwrap_or(0);
        let mut targets =
            all.iter().skip(at).chain(all.iter().take(at)).filter(|a| {
                Some(a.id.as_str()) != selected && (agents::blocked(a) || a.unseen > 0)
            });
        let available = targets.clone().count();
        if available == 0 {
            self.common.said = Some(Ok("no other agent needs you".into()));
            return Vec::new();
        }
        let offset = self.count.unwrap_or(1).saturating_sub(1) % available;
        let to = if backwards {
            targets.rev().nth(offset)
        } else {
            targets.nth(offset)
        };
        self.change_to(to.map(|a| a.id.clone()))
    }

    /// The first agent of the next section of the list, wrapping round.
    pub fn section_next(&mut self) -> Vec<Effect> {
        let to = agents::next_section(&self.common, self.count.unwrap_or(1));
        self.change_to(to)
    }

    fn change_agent(&mut self, step: isize) -> Vec<Effect> {
        let to = self.common.neighbour(step * self.times());
        self.change_to(to)
    }

    /// How often a moving action repeats: the number typed before its key, else once.
    fn times(&self) -> isize {
        self.count.unwrap_or(1) as isize
    }

    fn change_to(&mut self, agent: Option<String>) -> Vec<Effect> {
        if !self.common.in_tmux && self.common.pinned.is_some() {
            self.common
                .say("this part is pinned; run it without an id to follow");
            return Vec::new();
        }
        agent.map(Effect::Focus).into_iter().collect()
    }

    /// Selects the first agent whose id starts with `text`, else the first that contains it. With none, asks for
    /// the text on the last row.
    pub fn agent_jump(&mut self, text: Option<&str>) -> Vec<Effect> {
        let Some(text) = text else {
            self.common.mode = Mode::Jump(String::new());
            return Vec::new();
        };
        self.common.mode = Mode::Normal;
        match self.common.jump_match(text) {
            Some(id) => vec![Effect::Focus(id)],
            None => {
                self.common.say(format!("no agent matches '{text}'"));
                Vec::new()
            }
        }
    }

    pub fn searching(&self) -> bool {
        matches!(&self.part, Part::Talk(t) if t.search().is_some())
    }

    pub(super) fn stop_looking(&mut self) {
        if let Part::Talk(t) = &mut self.part {
            t.stop_looking();
        }
    }

    /// Searches the open conversation in Talk. With none, asks for the text on the last row; with empty text,
    /// closes the prompt without disturbing an active search or pick.
    pub fn search_conversation(&mut self, text: Option<String>) -> Vec<Effect> {
        let Part::Talk(t) = &mut self.part else {
            return Vec::new();
        };
        let Some(text) = text else {
            if t.editing(&self.common).is_some() {
                self.common.say("finish or Esc the edit first");
                return Vec::new();
            }
            self.common.mode = Mode::Search(String::new());
            return Vec::new();
        };
        self.common.mode = Mode::Normal;
        if !text.is_empty() {
            t.search_for(&mut self.common, text);
        }
        Vec::new()
    }

    /// Steps to the next older (`newer == false`) or newer (`newer == true`) match of the active search.
    pub fn search_next(&mut self, newer: bool) -> Vec<Effect> {
        let times = self.count.unwrap_or(1);
        if let Part::Talk(t) = &mut self.part {
            t.search_step(&mut self.common, newer, times);
        }
        Vec::new()
    }

    /// Ends the selected agent's turn.
    pub fn interrupt(&mut self) -> Vec<Effect> {
        match self.common.agent() {
            Some(id) => vec![Effect::Interrupt(id.to_owned())],
            None => {
                self.common.say("no agent selected");
                Vec::new()
            }
        }
    }

    /// Asks before stopping the selected agent.
    pub fn agent_stop(&mut self) -> Vec<Effect> {
        if let Some(id) = self.stop_target() {
            self.ask_stop(vec![id]);
        }
        Vec::new()
    }

    /// Asks before stopping the selected agent's displayed section, not the sections below it.
    pub fn section_stop(&mut self) -> Vec<Effect> {
        if let Some(id) = self.stop_target() {
            match agents::section_members(&self.common, &id) {
                Some(ids) => self.ask_stop(ids),
                None => self.common.say("not in a section"),
            }
        }
        Vec::new()
    }

    /// Like `ds`, acts on the selected agent's section, not on its own seat.
    pub fn section_rename(&mut self) -> Vec<Effect> {
        if self.kind() != Kind::Agents {
            self.common.say("cs names sections from the agents list");
        } else if self.common.status().is_none() {
            self.common.say("no agent selected");
        } else if let Some(head) = agents::section_head(&self.common) {
            self.common.mode = Mode::RenameSection {
                head: head.to_owned(),
                text: String::new(),
            };
        } else {
            self.common.say("not in a section");
        }
        Vec::new()
    }

    pub fn confirm_section_name(&mut self) -> Vec<Effect> {
        let Mode::RenameSection { head, text } =
            std::mem::replace(&mut self.common.mode, Mode::Normal)
        else {
            return Vec::new();
        };
        vec![Effect::RenameSection { head, text }]
    }

    fn can_create_seat(&mut self) -> bool {
        if self.common.in_tmux {
            return true;
        }
        if self.kind() != Kind::Talk {
            self.common.say("creation needs a Talk pane");
            return false;
        }
        if self.common.pinned.is_some() {
            self.common.say("run Talk without an id to create an agent");
            return false;
        }
        true
    }

    pub fn quick_chat(&mut self) -> Vec<Effect> {
        if !self.can_create_seat() {
            return Vec::new();
        }
        if self.kind() != Kind::Talk || self.common.pinned.is_some() {
            return vec![Effect::GoQuickTalk];
        }
        self.common.mode = Mode::CreatingSeat(Some(String::new()));
        vec![Effect::CreateQuickSeat]
    }

    pub fn talk_request(&mut self, request: TalkRequest) -> Vec<Effect> {
        let Part::Talk(talk) = &mut self.part else {
            return Vec::new();
        };
        match self.common.mode {
            Mode::CreatingSeat(_) | Mode::FinishingSeat(..) | Mode::Dictate { .. } => {
                return Vec::new();
            }
            _ if request == TalkRequest::Insert => {
                return if self.common.agent().is_some() {
                    self.write()
                } else {
                    Vec::new()
                };
            }
            _ if self.common.pinned.is_some() => return Vec::new(),
            Mode::Choosing | Mode::NamingSeat(..) => return Vec::new(),
            Mode::Output if self.ran.as_ref().is_some_and(|r| r.ended.is_none()) => {
                return Vec::new();
            }
            Mode::Insert => talk.leave_box(&mut self.common),
            Mode::Normal => (),
            _ => {
                self.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
        }
        self.clear_mouse_key_state();
        self.show_update = false;
        self.quick_chat()
    }

    /// The runner settles a ready quick chat before handling any more input.
    pub fn take_ready_quick(&mut self) -> Option<(SeatName, String)> {
        let Mode::FinishingSeat(name, Some(_)) = &self.common.mode else {
            return None;
        };
        if !self.common.agents.iter().any(|a| a.id == name.as_str()) {
            return None;
        }
        match std::mem::replace(&mut self.common.mode, Mode::Normal) {
            Mode::FinishingSeat(name, Some(text)) => Some((name, text)),
            _ => None,
        }
    }

    /// After following the new focus, only this seat can receive the draft.
    pub fn brief_quick(&mut self, name: &SeatName, text: &str) {
        if self.common.agent() != Some(name.as_str()) {
            self.common.said = Some(Ok(format!("started {name}")));
            return;
        }
        self.write();
        if !text.is_empty() {
            self.paste(text);
        }
    }

    /// Ask what to name an agent in this section, or a new section head.
    pub fn new_seat(&mut self, new_section: bool) -> Vec<Effect> {
        if !self.can_create_seat() {
            return Vec::new();
        }
        let Some(selected) = self.common.status().cloned() else {
            self.common.say("select an agent to copy defaults from");
            return Vec::new();
        };
        let section = if new_section {
            None
        } else {
            agents::section_head(&self.common).and_then(|head| {
                let title = agents::section_title(&self.common, head).to_owned();
                Some((head.parse().ok()?, title))
            })
        };
        let source = Box::new(Source {
            selected,
            section,
            new_section,
        });
        if self.common.in_tmux {
            self.seat_requests = self.seat_requests.wrapping_add(1);
            let title = source.title();
            self.common.mode = Mode::NamingSeat(self.seat_requests, source);
            vec![Effect::NamePopup(self.seat_requests, title)]
        } else {
            self.name_in_footer(source);
            Vec::new()
        }
    }

    fn name_in_footer(&mut self, source: Box<Source>) {
        self.common.mode = Mode::NameSeat {
            source,
            text: String::new(),
            invalid: false,
        };
    }

    fn seat_named(
        &mut self,
        request: u64,
        result: Result<Option<SeatName>, String>,
    ) -> Vec<Effect> {
        if !matches!(&self.common.mode, Mode::NamingSeat(current, _) if *current == request) {
            return Vec::new();
        }
        let Mode::NamingSeat(_, source) = std::mem::replace(&mut self.common.mode, Mode::Normal)
        else {
            return Vec::new();
        };
        match result {
            Ok(Some(name)) => return self.load_seat(name, source),
            Ok(None) => (),
            Err(_) => self.name_in_footer(source),
        }
        Vec::new()
    }

    pub fn seat_name(&mut self) -> Vec<Effect> {
        let Mode::NameSeat { source, text, .. } =
            std::mem::replace(&mut self.common.mode, Mode::Normal)
        else {
            return Vec::new();
        };
        if text.trim().is_empty() {
            return Vec::new();
        }
        let Ok(name) = text.trim().parse() else {
            self.common.mode = Mode::NameSeat {
                source,
                text,
                invalid: true,
            };
            return Vec::new();
        };
        self.load_seat(name, source)
    }

    fn load_seat(&mut self, name: SeatName, source: Box<Source>) -> Vec<Effect> {
        self.seat_requests = self.seat_requests.wrapping_add(1);
        self.common.mode = Mode::LoadSeat(self.seat_requests);
        vec![Effect::LoadSeat(self.seat_requests, name, source)]
    }

    pub fn create_seat(&mut self, edit: bool) -> Vec<Effect> {
        let Mode::ConfirmSeat(proposal) = std::mem::replace(&mut self.common.mode, Mode::Normal)
        else {
            return Vec::new();
        };
        if edit && !self.common.in_tmux {
            self.common.say("the seat editor needs tmux");
            return Vec::new();
        }
        self.common.mode = Mode::CreatingSeat(None);
        vec![Effect::CreateSeat(proposal, edit)]
    }

    fn stop_target(&mut self) -> Option<String> {
        if self.kind() != Kind::Agents {
            self.common
                .say("dd and ds stop agents from the agents list");
        } else if let Some(agent) = self.common.status() {
            return Some(agent.id.clone());
        } else {
            self.common.say("no agent selected");
        }
        None
    }

    fn ask_stop(&mut self, ids: Vec<String>) {
        if !self.stopping.as_ref().is_some_and(|s| s.remaining > 0) {
            self.common.mode = Mode::ConfirmStop(ids);
        }
    }

    pub fn confirm_stop(&mut self) -> Vec<Effect> {
        let Mode::ConfirmStop(ids) = std::mem::replace(&mut self.common.mode, Mode::Normal) else {
            return Vec::new();
        };
        self.stopping = Some(Stopping {
            remaining: ids.len(),
            stopped: 0,
            single: match ids.as_slice() {
                [id] => Some(id.clone()),
                _ => None,
            },
            failure: None,
            schedules: None,
        });
        ids.into_iter().map(Effect::StopAgent).collect()
    }

    /// Like `said`, a finished stop's notice lasts until the next normal-mode key.
    pub fn clear_stop_notice(&mut self) {
        if self.stopping.as_ref().is_some_and(|s| s.remaining == 0) {
            self.stopping = None;
        }
    }

    fn space_was_recent(&self, now: u64) -> bool {
        self.last_space
            .is_some_and(|last| now.saturating_sub(last) < HOLD_RELEASE_MS)
    }

    /// Milliseconds until a hold counts as released; tap recordings have no deadline here.
    pub(super) fn held_space_left(&self, now: u64) -> Option<u64> {
        match self.common.mode {
            Mode::Dictate {
                recording: Some(Recording { held: true, .. }),
                ..
            } => self
                .last_space
                .map(|last| HOLD_RELEASE_MS.saturating_sub(now.saturating_sub(last))),
            _ => None,
        }
    }

    /// Remember repeats even when this key does not act (e.g. while waiting for the text).
    pub(super) fn observe_space(&mut self, now: u64) -> bool {
        let recent = self.space_was_recent(now);
        self.last_space = Some(now);
        recent
    }

    /// Start, extend a hold, or finish a tap recording. Enter finishes either kind separately.
    pub fn dictate(&mut self, now: u64, recent_space: bool) -> Vec<Effect> {
        if let Mode::Dictate { recording, .. } = &mut self.common.mode {
            let Some(recording) = recording else {
                return Vec::new();
            };
            if recording.held || now.saturating_sub(recording.since) < HOLD_DETECT_MS {
                recording.held = true;
                return Vec::new();
            }
            return self.keep_dictation();
        }
        if recent_space
            || self.kind() != Kind::Talk
            || !(self.common.mode == Mode::Normal
                || self.common.mode == Mode::Insert && self.vim_idle())
        {
            return Vec::new();
        }
        let Some(agent) = self.common.agent().map(str::to_owned) else {
            self.common.say("no agent selected");
            return Vec::new();
        };
        if let Part::Talk(t) = &mut self.part {
            t.begin_dictation(agent);
        }
        self.dictations += 1;
        self.common.mode = Mode::Dictate {
            id: self.dictations,
            recording: Some(Recording {
                since: now,
                held: false,
            }),
        };
        vec![Effect::StartDictation(self.dictations)]
    }

    pub fn keep_dictation(&mut self) -> Vec<Effect> {
        if let Mode::Dictate { id, recording, .. } = &mut self.common.mode {
            if recording.take().is_some() {
                return vec![Effect::KeepDictation(*id)];
            }
        }
        Vec::new()
    }

    pub fn dictating(&self) -> bool {
        matches!(self.common.mode, Mode::Dictate { .. })
    }

    pub fn cancel_dictation(&mut self) -> Vec<Effect> {
        let Mode::Dictate { id, .. } = self.common.mode else {
            return Vec::new();
        };
        self.common.mode = Mode::Normal;
        self.common.said = None;
        if let Part::Talk(t) = &mut self.part {
            t.cancel_dictation();
        }
        vec![Effect::DropDictation(id)]
    }

    pub fn clear_dictation_notice(&mut self) {
        self.dictated_for = None;
    }

    /// Writes to the agent: here in a talk part, else in the window's talk pane.
    pub fn write(&mut self) -> Vec<Effect> {
        match &mut self.part {
            Part::Talk(t) => {
                t.write(&mut self.common);
                Vec::new()
            }
            _ if self.common.in_tmux => vec![Effect::GoTalk { insert: true }],
            _ => {
                self.common.say("write in a talk part: atm chat talk ID");
                Vec::new()
            }
        }
    }

    /// Starts a reply to the message selected in Talk.
    /// The picked message's text goes into the box, to replace the message when sent.
    pub fn edit(&mut self) -> Vec<Effect> {
        if let Part::Talk(t) = &mut self.part {
            t.edit(&mut self.common);
        }
        Vec::new()
    }

    pub fn reply(&mut self) -> Vec<Effect> {
        if let Part::Talk(t) = &mut self.part {
            t.reply(&mut self.common);
        }
        Vec::new()
    }

    /// Plain Enter takes an offered emoji or continues the line after a backslash; otherwise send.
    pub fn send(&mut self, plain_enter: bool) -> Vec<Effect> {
        if let (true, Part::Talk(t)) = (plain_enter, &mut self.part) {
            if t.take_emoji(&mut self.common) || t.continue_line(&mut self.common) {
                return Vec::new();
            }
        }
        self.send_draft(false)
    }

    pub(super) fn step_emoji(&mut self, back: bool) -> bool {
        match &mut self.part {
            Part::Talk(t) => t.step_emoji(&self.common, back),
            _ => false,
        }
    }

    /// Compare either side of an input action only when the pick could need resetting.
    pub(super) fn track_emoji<T>(&mut self, act: impl FnOnce(&mut Self) -> T) -> T {
        let before = match &self.part {
            Part::Talk(t) => t.picked_offer(&self.common),
            _ => None,
        };
        let result = act(self);
        if let (Some(before), Part::Talk(t)) = (before, &mut self.part) {
            t.after_emoji(&self.common, &before);
        }
        result
    }

    /// Sends the draft as a plain message, held until the agent's turn ends.
    pub fn send_held(&mut self) -> Vec<Effect> {
        self.send_draft(true)
    }

    fn send_draft(&mut self, hold: bool) -> Vec<Effect> {
        let Part::Talk(t) = &mut self.part else {
            self.common.mode = Mode::Normal;
            self.common.say("write in a talk part: atm chat talk ID");
            return Vec::new();
        };
        match t.take_command(&mut self.common) {
            Some(setting) => self.choose(setting),
            None => t.send(&mut self.common, hold),
        }
    }

    /// Opens the picker of the shown agent's model or effort; the pick is saved to its seat.
    fn choose(&mut self, setting: Setting) -> Vec<Effect> {
        let c = &mut self.common;
        let Some(seat) = c.agent().and_then(|id| id.parse().ok()) else {
            c.say("no agent selected");
            return Vec::new();
        };
        if !c.in_tmux {
            c.say(format!("/{} needs tmux", setting.field()));
            return Vec::new();
        }
        let harness = c.status().map(|agent| agent.harness.clone());
        c.mode = Mode::Choosing;
        vec![Effect::Choose {
            seat,
            setting,
            harness,
        }]
    }

    // About the window: carried out by asking tmux.

    /// Opens the trace pane, or closes it.
    pub fn trace_toggle(&mut self) -> Vec<Effect> {
        self.common.needs_tmux(Effect::ToggleTrace)
    }

    /// Opens the profile pane, or closes it.
    pub fn profile_toggle(&mut self) -> Vec<Effect> {
        self.common.needs_tmux(Effect::ToggleProfile)
    }

    /// Opens the picker of the selected agent's skills and MCP servers; the lists he changes are saved to its
    /// seat. One at a time: while it is open the part takes no keys.
    pub fn choose_skills(&mut self) -> Vec<Effect> {
        let c = &mut self.common;
        let Some(seat) = c.agent().and_then(|id| id.parse().ok()) else {
            c.say("no agent selected");
            return Vec::new();
        };
        if !c.in_tmux {
            c.say("the picker needs tmux");
            return Vec::new();
        }
        c.mode = Mode::Choosing;
        vec![Effect::ChooseSkills(seat)]
    }

    /// Edit the selected seat in a popup; Talk's `e` edits a message instead.
    pub fn edit_seat(&mut self) -> Vec<Effect> {
        if self.seat_editing {
            self.common.say("seat edit already open");
            return Vec::new();
        }
        let Some(name) = self.common.agent().and_then(|id| id.parse().ok()) else {
            self.common.say("no agent selected");
            return Vec::new();
        };
        if !self.common.in_tmux {
            self.common.say("seat edit needs tmux");
            return Vec::new();
        }
        self.seat_editing = true;
        vec![Effect::EditSeat(name)]
    }

    /// A second talk pane, pinned to the selected agent.
    pub fn talk_second(&mut self) -> Vec<Effect> {
        match self.common.agent().map(str::to_owned) {
            Some(id) => self.common.needs_tmux(Effect::SecondTalk(id)),
            None => {
                self.common.say("no agent selected");
                Vec::new()
            }
        }
    }

    /// The default layout back.
    pub fn layout_default(&mut self) -> Vec<Effect> {
        self.common.needs_tmux(Effect::DefaultLayout)
    }

    /// Opens the pane of his own `atm-chat-NAME`. With no name, offers those on PATH to choose from.
    pub fn open_pane(&mut self, name: Option<String>) -> Vec<Effect> {
        match name {
            None => self.common.needs_tmux(Effect::ListPanes),
            Some(name) => {
                if matches!(self.common.mode, Mode::Pick(..)) {
                    self.common.mode = Mode::Normal;
                }
                self.common.needs_tmux(Effect::OpenPane(name))
            }
        }
    }

    /// Moves the cursor to the window's talk pane.
    pub fn go_talk(&mut self) -> Vec<Effect> {
        self.common.needs_tmux(Effect::GoTalk { insert: false })
    }

    // A part's own screen: exists only inside this running part. Over an overlay they act on it; else on the
    // part's body, each part in its own way.

    /// j/k select messages; j past the last selection enters the Vim box when available.
    pub fn step_message(&mut self, by: isize) -> Vec<Effect> {
        let times = self.times();
        if let Part::Talk(t) = &mut self.part {
            for _ in 0..times {
                if by > 0 && t.down_into_box(&mut self.common) {
                    break;
                }
                t.pick(by);
            }
            Vec::new()
        } else {
            self.move_by(by * times)
        }
    }

    pub fn vim_idle(&self) -> bool {
        matches!(&self.part, Part::Talk(t) if t.vim_idle())
    }

    /// Keys typed into the box are text: the plain box, or Vim's insert or replace mode.
    pub fn writing_text(&self) -> bool {
        self.common.mode == Mode::Insert
            && self
                .vim_mode()
                .is_none_or(|mode| mode.starts_with(['i', 'R']))
    }

    /// Ctrl-V while writing, or a paste that brings no text: the clipboard may hold a picture for the draft.
    pub fn picture(&mut self) -> Vec<Effect> {
        match &self.part {
            Part::Talk(t) => t.picture(&self.common),
            _ => Vec::new(),
        }
    }

    pub fn mouse(&mut self, event: MouseEvent) -> Vec<Effect> {
        match self.kind() {
            Kind::Agents => self.mouse_agents(event),
            Kind::Talk if !self.dictating() => self.mouse_talk(event),
            Kind::Profile if self.common.mode == Mode::Normal => {
                self.mouse_next_key(event.kind);
                match event.kind {
                    MouseEventKind::ScrollUp => self.move_by(-WHEEL_ROWS),
                    MouseEventKind::ScrollDown => self.move_by(WHEEL_ROWS),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// A press or a turn of the wheel in normal mode counts as the next key.
    fn mouse_next_key(&mut self, kind: MouseEventKind) {
        if self.common.mode == Mode::Normal
            && matches!(
                kind,
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            self.clear_mouse_key_state();
        }
    }

    fn clear_mouse_key_state(&mut self) {
        self.common.said = None;
        self.clear_stop_notice();
        self.clear_dictation_notice();
        self.prefix = None;
        self.count = None;
    }

    fn mouse_agents(&mut self, event: MouseEvent) -> Vec<Effect> {
        // The list's mouse must not answer a stop question or interact with prompts or overlays.
        if self.common.mode != Mode::Normal
            || (matches!(event.kind, MouseEventKind::Down(_))
                && event.modifiers.contains(KeyModifiers::CONTROL))
        {
            return Vec::new();
        }
        self.mouse_next_key(event.kind);
        let at = Position::new(event.column, event.row);
        let Some(hits) = self.agent_hits.as_ref() else {
            return Vec::new();
        };
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) if event.modifiers.is_empty() => {
                let Some(id) = hits.agent_at(at) else {
                    return Vec::new();
                };
                let mut effects = vec![Effect::Focus(id.to_owned())];
                if self.common.in_tmux {
                    effects.push(Effect::GoTalk { insert: true });
                }
                effects
            }
            MouseEventKind::ScrollUp if hits.contains(at) => self.move_by(-1),
            MouseEventKind::ScrollDown if hits.contains(at) => self.move_by(1),
            _ => Vec::new(),
        }
    }

    fn talk_hit(&self, at: Position) -> Option<TalkHit> {
        if !matches!(self.common.mode, Mode::Normal | Mode::Insert) {
            return None;
        }
        if self.draft_area.contains(at) {
            return Some(TalkHit::Draft);
        }
        self.message_rows.at(at).map(TalkHit::Message)
    }

    /// Press and release on the same target click it; drags still copy text, and the wheel scrolls.
    fn mouse_talk(&mut self, event: MouseEvent) -> Vec<Effect> {
        let at = Position::new(event.column, event.row);
        let cell = (usize::from(at.x), usize::from(at.y));
        self.mouse_next_key(event.kind);
        match event.kind {
            // Ctrl-click is for links: tmux, or the terminal, opens them.
            MouseEventKind::Down(MouseButton::Left)
                if !event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let target = if event.modifiers.is_empty() {
                    self.talk_hit(at)
                } else {
                    None
                };
                self.talk_press = Some(TalkPress { at, target });
                self.selection = Some(Selection {
                    anchor: cell,
                    head: cell,
                    dragged: false,
                });
            }
            MouseEventKind::Down(MouseButton::Left) => self.talk_press = None,
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(press) = &mut self.talk_press {
                    press.target = None;
                    if let Some(selection) = &mut self.selection {
                        selection.dragged |= selection.anchor != cell;
                        selection.head = cell;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(press) = self.talk_press.take() else {
                    return Vec::new();
                };
                if let Some(target) = press.target.filter(|target| {
                    event.modifiers.is_empty()
                        && press.at == at
                        && self.talk_hit(at) == Some(*target)
                }) {
                    self.unselect();
                    match target {
                        TalkHit::Draft if self.common.mode == Mode::Normal => return self.write(),
                        TalkHit::Message(id) => {
                            let writing = self.common.mode == Mode::Insert;
                            if let Part::Talk(t) = &mut self.part {
                                t.pick_at(&mut self.common, id);
                            }
                            // Like k after Esc, don't bring a notice from before the draft back.
                            if writing && self.common.mode == Mode::Normal {
                                self.clear_mouse_key_state();
                            }
                        }
                        _ => {}
                    }
                    return Vec::new();
                }
                let text = self
                    .selection
                    .as_ref()
                    .map(|selection| copy::text(&self.screen, selection))
                    .unwrap_or_default();
                if text.is_empty() {
                    self.selection = None;
                } else {
                    return vec![Effect::Copy(text)];
                }
            }
            MouseEventKind::ScrollUp => {
                self.unselect();
                return self.move_by(-WHEEL_ROWS);
            }
            MouseEventKind::ScrollDown => {
                self.unselect();
                return self.move_by(WHEEL_ROWS);
            }
            _ => {}
        }
        Vec::new()
    }

    /// A key takes the shown selection away.
    pub fn unselect(&mut self) {
        self.talk_press = None;
        self.selection = None;
    }

    /// y: the picked message, as it was written, goes to the clipboard.
    pub fn copy_message(&mut self) -> Vec<Effect> {
        let text = match &self.part {
            Part::Talk(t) => t.picked_text(),
            _ => None,
        };
        match text {
            Some(text) => vec![Effect::Copy(text)],
            None => {
                self.common.say("j k pick a message, then y copies it");
                Vec::new()
            }
        }
    }

    /// The embedded editor's mode, only while its box owns the keys.
    pub fn vim_mode(&self) -> Option<&str> {
        if self.common.mode != Mode::Insert {
            return None;
        }
        match &self.part {
            Part::Talk(t) => t.vim_mode(),
            _ => None,
        }
    }

    /// None uses the terminal's default; Vim uses a bar in insert/replace and a block otherwise.
    pub fn cursor_bar(&self) -> Option<bool> {
        if !self.common.terminal_focused {
            return None;
        }
        self.vim_mode().map(|mode| mode.starts_with(['i', 'R']))
    }

    /// The web links in the frame drawn last, by its rows and columns.
    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn up(&mut self) -> Vec<Effect> {
        self.move_by(-self.times())
    }

    pub fn down(&mut self) -> Vec<Effect> {
        self.move_by(self.times())
    }

    pub fn half_up(&mut self) -> Vec<Effect> {
        self.move_by(-self.half() * self.times())
    }

    pub fn half_down(&mut self) -> Vec<Effect> {
        self.move_by(self.half() * self.times())
    }

    pub fn top(&mut self) -> Vec<Effect> {
        self.move_by(isize::MIN)
    }

    pub fn bottom(&mut self) -> Vec<Effect> {
        self.move_by(isize::MAX)
    }

    fn half(&self) -> isize {
        (self.common.height / 2).max(1) as isize
    }

    /// Down (`by` > 0) or up: the help's or the output's scroll, the choice of panes, or the part's own.
    fn move_by(&mut self, by: isize) -> Vec<Effect> {
        match &mut self.common.mode {
            Mode::Help => {
                self.help_top = self.help_top.saturating_add_signed(by).min(self.help_last);
                Vec::new()
            }
            Mode::Output => {
                if let Some(r) = &mut self.ran {
                    // Its scroll counts rows up from the newest.
                    r.scroll = match by {
                        isize::MAX => 0,
                        by => r.scroll.saturating_add_signed(by.saturating_neg()),
                    };
                }
                Vec::new()
            }
            Mode::Pick(names, at) => {
                let last = names.len().saturating_sub(1);
                *at = at.saturating_add_signed(by).min(last);
                Vec::new()
            }
            _ => match &mut self.part {
                Part::Agents(list) => list.scroll_by(&self.common, by),
                Part::Talk(t) => t.scroll_by(by),
                Part::Trace(t) => t.scroll_by(&self.common, by),
                Part::Profile(p) => {
                    p.scroll_by(by);
                    Vec::new()
                }
            },
        }
    }

    /// Opens what is selected: in a trace, the tool result, or closes it.
    pub fn open(&mut self) -> Vec<Effect> {
        match &mut self.part {
            Part::Trace(t) => t.open_selected(&mut self.common),
            _ => {
                self.common.say("Enter opens a tool result in a trace part");
                Vec::new()
            }
        }
    }

    /// Runs `line` as an atm command. With none: asks for it on the last row, or shows the one still running (one
    /// command at a time).
    pub fn command_line(&mut self, line: Option<String>) -> Vec<Effect> {
        match line {
            Some(line) => {
                self.common.mode = Mode::Normal;
                self.run_line(line)
            }
            None => {
                self.common.mode = match &self.ran {
                    Some(r) if r.ended.is_none() => Mode::Output,
                    _ => Mode::Command(String::new()),
                };
                self.recall = None;
                Vec::new()
            }
        }
    }

    /// Stops the `:` command still running, leaving its output open; with none running, closes its output.
    pub fn command_stop(&mut self) -> Vec<Effect> {
        if self.ran.as_ref().is_some_and(|r| r.ended.is_none()) {
            vec![Effect::Stop]
        } else {
            self.close_output();
            Vec::new()
        }
    }

    /// Shows the keys, from the first. Whether they fit is known once they are drawn.
    pub fn help(&mut self) -> Vec<Effect> {
        self.common.mode = Mode::Help;
        (self.help_top, self.help_last) = (0, 0);
        Vec::new()
    }

    /// Open or refresh the usage sheet. One request can serve a close/reopen without starting a second probe.
    pub fn read_usage(&mut self) -> Vec<Effect> {
        self.common.mode = Mode::Usage;
        if matches!(self.usage, Usage::Reading) {
            return Vec::new();
        }
        self.usage = Usage::Reading;
        vec![Effect::ReadUsage]
    }

    /// Clears the last row's notice and any picked message.
    pub fn dismiss(&mut self) -> Vec<Effect> {
        self.common.said = None;
        if let Part::Talk(t) = &mut self.part {
            t.let_go();
        }
        Vec::new()
    }

    /// Back to normal mode: stops writing, drops what is typed on the last row, closes an overlay. Closing a
    /// command's output stops the command: nothing runs out of sight.
    pub fn leave(&mut self) -> Vec<Effect> {
        if self.common.mode == Mode::Output {
            let running = self.ran.as_ref().is_some_and(|r| r.ended.is_none());
            self.close_output();
            return if running {
                vec![Effect::Stop]
            } else {
                Vec::new()
            };
        }
        self.common.mode = Mode::Normal;
        Vec::new()
    }

    /// Ends this part.
    pub fn quit(&mut self) -> Vec<Effect> {
        vec![Effect::Quit]
    }

    // ---- typing: keys that edit text are not actions ----

    /// A key typed into a jump or name prompt.
    pub fn type_prompt(&mut self, key: KeyEvent) {
        let (text, section) = match &mut self.common.mode {
            Mode::Jump(text) | Mode::Search(text) => (text, false),
            Mode::RenameSection { text, .. } => (text, true),
            Mode::NameSeat { text, invalid, .. } => {
                *invalid = false;
                (text, false)
            }
            _ => return,
        };
        match key.code {
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if section => append_section_name(text, std::iter::once(c)),
            KeyCode::Char(c) => text.push(c),
            _ => {}
        }
    }

    /// A key typed into the `:` line: editing, Up and Down for earlier lines, Tab to complete.
    pub fn type_command(&mut self, key: KeyEvent) {
        let Mode::Command(text) = &self.common.mode else {
            return;
        };
        let mut text = text.clone();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let last = self.history.len().checked_sub(1);
                self.recall = match (key.code, self.recall) {
                    (KeyCode::Up, None) => last,
                    (KeyCode::Up, Some(at)) => Some(at.saturating_sub(1)),
                    (_, Some(at)) if Some(at) < last => Some(at + 1),
                    _ => None,
                };
                let recalled = self.recall.and_then(|at| self.history.get(at));
                text = recalled.cloned().unwrap_or_default();
            }
            KeyCode::Tab => {
                let agents: Vec<String> = self.common.agents.iter().map(|a| a.id.clone()).collect();
                text = complete(&text, &self.commands, &agents);
            }
            KeyCode::Char('u') if ctrl => text.clear(),
            KeyCode::Char('w') if ctrl => {
                let kept = text.trim_end().rfind(' ').map_or(0, |at| at + 1);
                text.truncate(kept);
            }
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if !ctrl => text.push(c),
            _ => {}
        }
        self.common.mode = Mode::Command(text);
    }

    /// A key typed into the draft, while writing.
    pub fn type_draft(&mut self, key: KeyEvent) {
        match &mut self.part {
            Part::Talk(t) => t.type_key(&mut self.common, key),
            _ => self.common.mode = Mode::Normal,
        }
    }

    // ---- what the actions share ----

    /// Runs a `:` line: kept for Up, its words made, and started unless they are wrong.
    fn run_line(&mut self, text: String) -> Vec<Effect> {
        let line = text.trim().to_owned();
        self.recall = None;
        if line.is_empty() {
            return Vec::new();
        }
        match line.as_str() {
            "q" | "quit" => return self.quit(),
            "qa" | "qall" => return vec![Effect::QuitChat],
            _ => {}
        }
        if self.history.last() != Some(&line) {
            self.history.push(line.clone());
        }
        let words = match parse(&line, self.common.agent()) {
            Ok(words) => words,
            Err(e) => {
                self.common.say(e);
                return Vec::new();
            }
        };
        // A part's own terminal is its own: of `atm chat`, only `focus` runs from here.
        if words.first().is_some_and(|w| w == "chat") && words.get(1).is_none_or(|w| w != "focus") {
            self.common
                .say("atm chat runs in a pane of its own; :chat focus works here");
            return Vec::new();
        }
        self.runs += 1;
        self.ran = Some(Ran {
            run: self.runs,
            line,
            output: Vec::new(),
            ended: None,
            started: None,
            scroll: 0,
        });
        vec![Effect::Run(self.runs, words)]
    }

    /// Offers `names` to open; says so when there are none.
    pub fn pick(&mut self, names: Vec<String>) {
        if names.is_empty() {
            self.common.say("no atm-chat-NAME programs on PATH");
        } else {
            self.common.mode = Mode::Pick(names, 0);
        }
    }

    fn close_output(&mut self) {
        self.common.mode = Mode::Normal;
        self.ran = None;
    }

    /// Insert text pasted in one go: into a prompt, or the draft being written. The terminal's own paste key
    /// brings no text when the clipboard holds a picture: in the box, that asks for the picture.
    pub fn paste(&mut self, text: &str) -> Vec<Effect> {
        if let Mode::CreatingSeat(Some(kept)) | Mode::FinishingSeat(_, Some(kept)) =
            &mut self.common.mode
        {
            kept.push_str(text);
            return Vec::new();
        }
        if let Mode::Command(line) | Mode::Search(line) = &mut self.common.mode {
            line.push_str(&text.replace(['\n', '\r'], " "));
            return Vec::new();
        }
        if let Mode::RenameSection { text: line, .. } = &mut self.common.mode {
            append_section_name(line, text.chars());
            return Vec::new();
        }
        if let Mode::NameSeat {
            text: line,
            invalid,
            ..
        } = &mut self.common.mode
        {
            line.push_str(&text.replace(['\n', '\r'], " "));
            *invalid = false;
            return Vec::new();
        }
        if text.is_empty() {
            return self.picture();
        }
        self.track_emoji(|app| {
            if let Part::Talk(t) = &mut app.part {
                t.paste(&mut app.common, text);
            }
        });
        Vec::new()
    }
}

fn append_section_name(line: &mut String, text: impl Iterator<Item = char>) {
    let room = SECTION_NAME_CHARS.saturating_sub(line.chars().count());
    line.extend(text.take(room).map(|ch| match ch {
        '\n' | '\r' | '\x0b' | '\x0c' | '\u{85}' | '\u{2028}' | '\u{2029}' => ' ',
        ch => ch,
    }));
}

// ---- drawing ----

pub const DIM: Style = Style::new().fg(Color::DarkGray);
pub const RED: Style = Style::new().fg(Color::Red);
pub const GREEN: Style = Style::new().fg(Color::Green);
pub const YELLOW: Style = Style::new().fg(Color::Yellow);
pub const BLUE: Style = Style::new().fg(Color::Blue);
pub const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);

impl App {
    /// The first row, set in a rule: the part or its agent in bold, and whether it follows at the right.
    pub fn title(&self, width_: usize) -> Line<'static> {
        if width_ < 4 {
            return Line::styled("─".repeat(width_), DIM);
        }
        let c = &self.common;
        let how = match (&c.pinned, c.agent()) {
            (Some(_), _) => "pinned",
            (None, Some(_)) => "follows",
            (None, None) => "follows: none",
        };
        let (name, name_style, rest, right) = match (self.kind(), c.agent()) {
            (kind @ (Kind::Agents | Kind::Profile), _) => {
                (kind.name().to_owned(), BOLD, String::new(), None)
            }
            (Kind::Talk, Some(id)) => (id.to_owned(), GREEN.patch(BOLD), String::new(), Some(how)),
            (kind, Some(id)) => {
                let live = match c.status().map(|s| &s.work) {
                    Some(Work::Working { .. }) => " · live",
                    Some(Work::Idle) => " · ended",
                    None => "",
                };
                (
                    kind.name().to_owned(),
                    BOLD,
                    format!(" · {id}{live}"),
                    Some(how),
                )
            }
            (kind, None) => (kind.name().to_owned(), BOLD, String::new(), Some(how)),
        };
        // `─ name rest ───── right ─`: normally the right goes first; talk gives up its summary first.
        const MIN_RULE: usize = 3;
        let tail = right
            .map(|r| format!(" {r} ─"))
            .filter(|t| width_ >= 3 + width(&name) + MIN_RULE + width(t));
        let tail_w = tail.as_deref().map_or(0, width);
        let room = width_.saturating_sub(3 + tail_w);
        let name = fit(&name, room);
        let rest_room = room - width(&name);
        let rest = match self.kind() {
            Kind::Talk => {
                const SEP: &str = " · ";
                let summary_room = rest_room.saturating_sub(width(SEP) + MIN_RULE);
                let summary = c.status().map_or("", |s| s.summary.trim());
                // Do not start a summary without room for the follow marker and more than an ellipsis.
                if tail.is_some() && summary_room >= 2 && !summary.is_empty() {
                    format!("{SEP}{}", fit(summary, summary_room))
                } else {
                    String::new()
                }
            }
            _ => fit(&rest, rest_room),
        };
        let fill = rest_room - width(&rest);
        let mut spans = vec![
            Span::styled("─ ", DIM),
            Span::styled(name, name_style),
            Span::styled(rest, DIM),
            Span::styled(format!(" {}", "─".repeat(fill)), DIM),
        ];
        spans.extend(tail.map(|t| Span::styled(t, DIM)));
        Line::from(spans)
    }

    /// The last row: the mode and the main keys or notice, or a prompt with its cursor column.
    pub fn footer(&self, width_: usize) -> (Line<'static>, Option<u16>) {
        self.footer_with_hidden_rows(width_, 0)
    }

    fn footer_with_hidden_rows(
        &self,
        width_: usize,
        more_below: usize,
    ) -> (Line<'static>, Option<u16>) {
        let c = &self.common;
        // Do not replace a live confirmation with a connection notice: y still acts on its snapshot.
        let prefix = self.prefix.filter(|_| c.mode == Mode::Normal);
        if c.mode == Mode::Normal && prefix.is_none() && self.count.is_none() {
            if let Some(agent) = &self.dictated_for {
                let (head, tail) = ("the words are in ", "'s draft");
                let name = fit(agent, width_.saturating_sub(width(head) + width(tail)));
                return (
                    Line::styled(fit(&format!("{head}{name}{tail}"), width_), GREEN),
                    None,
                );
            }
            if let Some(batch) = &self.stopping {
                let (text, style) = batch.notice(width_);
                return (Line::styled(fit(&text, width_), style), None);
            }
        }
        if let Some(why) = c.lost.as_ref().filter(|_| {
            prefix.is_none() && !self.dictating() && !matches!(c.mode, Mode::ConfirmStop(_))
        }) {
            return (
                Line::styled(fit(&format!("{why}; retrying"), width_), RED),
                None,
            );
        }
        if c.mode == Mode::Normal && prefix.is_none() && self.count.is_none() && self.show_update {
            if let Some((line, _)) = &self.last_update {
                return (Line::styled(fit(line, width_), BOLD), None);
            }
        }
        let (tag, rest, style) = match &c.mode {
            Mode::CreatingSeat(Some(text)) | Mode::FinishingSeat(_, Some(text))
                if !text.is_empty() =>
            {
                let label = fit("CREATE  ", width_.saturating_sub(1));
                let text = prompt(
                    "",
                    &text.replace('\r', " "),
                    width_.saturating_sub(width(&label)),
                );
                let cursor = (width(&label) + text.width()) as u16;
                return (
                    Line::from(vec![Span::styled(label, BOLD), text]),
                    Some(cursor),
                );
            }
            Mode::Command(text) => {
                let prompt = prompt(":", text, width_);
                let cursor = prompt.width() as u16;
                return (Line::from(prompt), Some(cursor));
            }
            Mode::Jump(text) => {
                let label = fit("agent: ", width_.saturating_sub(1));
                let label_width = width(&label);
                let typed = prompt("", text, width_.saturating_sub(label_width));
                let cursor = label_width + typed.width();
                let hit = c.jump_match(text).unwrap_or_else(|| "no match".into());
                let hint = fit(&format!("   → {hit}"), width_.saturating_sub(cursor));
                return (
                    Line::from(vec![
                        Span::styled(label, DIM),
                        typed,
                        Span::styled(hint, DIM),
                    ]),
                    Some(cursor as u16),
                );
            }
            Mode::Search(text) => {
                let label = fit("search: ", width_.saturating_sub(1));
                let label_width = width(&label);
                let text = prompt("", text, width_.saturating_sub(label_width));
                let cursor = (label_width + text.width()) as u16;
                return (
                    Line::from(vec![Span::styled(label, DIM), text]),
                    Some(cursor),
                );
            }
            Mode::RenameSection { head, text } => {
                let title = fit(agents::section_title(c, head), width_.saturating_sub(7) / 2);
                let label = fit(&format!("name {title}: "), width_.saturating_sub(1));
                let label_width = width(&label);
                let text = prompt("", text, width_.saturating_sub(label_width));
                let cursor = (label_width + text.width()) as u16;
                return (
                    Line::from(vec![Span::styled(label, DIM), text]),
                    Some(cursor),
                );
            }
            Mode::NameSeat {
                source,
                text,
                invalid,
            } => {
                let error = if *invalid {
                    invalid_seat_name_hint(text)
                } else {
                    ""
                };
                let room = width_.saturating_sub(width(error));
                let label = source.prompt(room.saturating_sub(8));
                let label_width = width(&label);
                let text = prompt("", text, room.saturating_sub(label_width));
                let cursor = label_width + text.width();
                return (
                    Line::from(vec![
                        Span::styled(label, DIM),
                        text,
                        Span::styled(fit(error, width_), RED),
                    ]),
                    Some(cursor as u16),
                );
            }
            Mode::NamingSeat(..) => ("CREATE".into(), "naming…".into(), DIM),
            Mode::LoadSeat(_) => (
                "CREATE".to_owned(),
                "reading seat defaults…".to_owned(),
                DIM,
            ),
            Mode::ConfirmSeat(_) => {
                let hints = if width_ >= 42 {
                    "Enter create · e edit · Esc cancels"
                } else {
                    "Enter · e edit · Esc"
                };
                ("CREATE".into(), hints.into(), DIM)
            }
            Mode::CreatingSeat(_) => (
                "CREATE".to_owned(),
                "creating and starting…".to_owned(),
                DIM,
            ),
            Mode::Choosing => {
                let hints = match self.kind() {
                    Kind::Talk => "j k · Enter picks · Esc closes",
                    _ => "Space tick · Enter save",
                };
                ("CHOOSE".to_owned(), hints.to_owned(), DIM)
            }
            Mode::FinishingSeat(..) => (
                "CREATE".to_owned(),
                "waiting for agent · Esc closes".to_owned(),
                DIM,
            ),
            Mode::ConfirmStop(ids) => {
                let suffix = "? y / n";
                let name = match ids.as_slice() {
                    [id] => fit(id, width_.saturating_sub(width("stop ") + width(suffix))),
                    _ => format!("these {}", ids.len()),
                };
                return (
                    Line::styled(fit(&format!("stop {name}{suffix}"), width_), RED),
                    None,
                );
            }
            Mode::Dictate {
                recording: Some(recording),
                ..
            } => {
                let secs = now_ms().saturating_sub(recording.since) / 1000;
                let finish = if recording.held {
                    "let go to finish"
                } else {
                    "Space stops"
                };
                (
                    "NORMAL".into(),
                    format!(
                        "● recording {}:{:02} · {finish} · Esc drops it",
                        secs / 60,
                        secs % 60
                    ),
                    RED,
                )
            }
            Mode::Dictate {
                recording: None, ..
            } => (
                "NORMAL".into(),
                "turning speech into text… · Esc drops it".into(),
                DIM,
            ),
            Mode::Pick(..) => ("OPEN".to_owned(), "j k · Enter opens · Esc".to_owned(), DIM),
            Mode::Output => {
                let keys = match self.ran.as_ref().map(|r| &r.ended) {
                    Some(None) => "Esc stops · j k scroll · q closes",
                    _ => "j k scroll · q closes",
                };
                ("OUTPUT".to_owned(), keys.to_owned(), DIM)
            }
            Mode::Insert => {
                let (picked, editing, sending, emoji) = match &self.part {
                    Part::Talk(t) => (
                        t.picked(),
                        t.editing(c),
                        c.agent().is_some_and(|agent| t.send_pending(agent)),
                        t.offers_emoji(c),
                    ),
                    _ => (None, None, false, false),
                };
                let open = c.status().and_then(|s| s.blocked.first());
                let enter = match (editing, picked, open) {
                    (Some(id), ..) => format!("Enter replaces {id}"),
                    (None, Some(id), _) => format!("Enter replies to {id}"),
                    (None, None, Some(open)) => format!("Enter answers {open}"),
                    (None, None, None) => "Enter send".to_owned(),
                };
                let vim = self.vim_mode().and_then(|mode| mode.chars().next());
                let (tag, keys) = match vim {
                    None => ("INSERT", "Alt-Enter hold · \\ Enter new line · Esc"),
                    Some('i') => (
                        "INSERT",
                        "Alt-Enter hold · \\ Enter new line · Esc Vim keys",
                    ),
                    Some('R') => (
                        "REPLACE",
                        "Alt-Enter hold · \\ Enter new line · Esc Vim keys",
                    ),
                    Some('v' | 'V' | '\u{16}') => ("VISUAL", "Alt-Enter hold · Esc cancels"),
                    Some(_) => (
                        "NORMAL",
                        "Alt-Enter hold · k up to messages · Esc leaves the box",
                    ),
                };
                // An edit keeps its message's urgency: there is nothing to hold.
                let keys = match editing {
                    Some(_) => keys.trim_start_matches("Alt-Enter hold · "),
                    None => keys,
                };
                match &c.said {
                    // A fault is shown while writing too: a send refused, or no picture to paste.
                    Some(Err(text)) => (tag.to_owned(), text.clone(), RED),
                    _ if emoji => (tag.to_owned(), "Enter emoji · Tab pick".to_owned(), DIM),
                    _ if sending => (tag.to_owned(), "sending draft…".to_owned(), DIM),
                    _ => (tag.to_owned(), format!("{enter} · {keys}"), DIM),
                }
            }
            // Any other key closes it too: the words name one, to fit the narrow parts.
            Mode::Help if self.help_last > 0 => {
                ("HELP".to_owned(), "j k scroll · Esc closes".to_owned(), DIM)
            }
            Mode::Help => ("HELP".to_owned(), "any key closes".to_owned(), DIM),
            Mode::Usage => (
                "USAGE".to_owned(),
                "r refresh · other closes".to_owned(),
                DIM,
            ),
            Mode::Normal => match &c.said {
                Some(Ok(text)) => ("NORMAL".to_owned(), text.clone(), GREEN),
                Some(Err(text)) => ("NORMAL".to_owned(), text.clone(), RED),
                None => {
                    let keys = match &self.part {
                        Part::Talk(t) => {
                            if t.searching_earlier() {
                                "searching older…".to_owned()
                            } else if let Some(query) = t.search() {
                                let room = width_.saturating_sub(width("NORMAL") + 2);
                                let full = format!("/{query} · n older · N newer · Esc ends");
                                if width(&clean(&full).replace('\n', " ")) <= room {
                                    full
                                } else {
                                    let suffix = " · n N · Esc";
                                    let text = fit(query, room.saturating_sub(1 + width(suffix)));
                                    format!("/{text}{suffix}")
                                }
                            } else {
                                let keys = match (t.editing(c), t.picked()) {
                                    (Some(id), _) => {
                                        format!(
                                            "editing {id} · i back to the box · Esc drops the edit"
                                        )
                                    }
                                    (None, Some(_)) if t.can_edit(c) => {
                                        "r reply · e edit · y copy · j k another · Esc lets go"
                                            .to_owned()
                                    }
                                    (None, Some(_)) => {
                                        "r reply · y copy · j k another · Esc lets go".to_owned()
                                    }
                                    (None, None) => "j k pick a message · ? keys".to_owned(),
                                };
                                if more_below > 0 {
                                    format!("more below · G newest · {keys}")
                                } else {
                                    keys
                                }
                            }
                        }
                        Part::Profile(_) => {
                            let hints = "j k · p hide · ? keys";
                            if more_below > 0 {
                                format!("{more_below} more below · {hints}")
                            } else {
                                hints.to_owned()
                            }
                        }
                        _ => "? keys".to_owned(),
                    };
                    ("NORMAL".to_owned(), keys, DIM)
                }
            },
        };
        // A number waiting for its key is shown in place of the hints.
        let (rest, style) = match (prefix, self.count) {
            (Some(prefix), _) => (prefix.to_string(), Style::new()),
            (_, Some(count)) => (count.to_string(), Style::new()),
            _ => (rest, style),
        };
        (
            Line::from(vec![
                Span::styled(fit(&tag, width_), BOLD),
                Span::styled(
                    fit(&format!("  {rest}"), width_.saturating_sub(width(&tag))),
                    style,
                ),
            ]),
            None,
        )
    }

    /// The keys: the part's own moving keys first, then the shared ones, then the talk part's writing keys.
    pub fn help_body(&self, width_: usize) -> Vec<Line<'static>> {
        let next = match self.part {
            Part::Talk(_) => {
                "older / newer match; with no search, next / previous agent that needs you"
            }
            _ => "next / previous agent that needs you",
        };
        let find: &[(&str, &str)] = match self.part {
            Part::Talk(_) => &[
                ("/", "search this conversation"),
                ("f", "jump to an agent by name"),
            ],
            _ => &[("f /", "jump to an agent by name")],
        };
        let before: &[(&str, &str)] = &[
            ("J K", "previous / next agent"),
            ("n N", next),
            ("#", "next section of the agents list"),
            ("3j", "a number before a moving key repeats it"),
        ];
        let after: &[(&str, &str)] = &[
            (":", "an atm command, as :send % \"text\"; % is this agent"),
            ("s", "interrupt the agent's turn"),
            ("i", "write to the agent"),
            ("t", "trace pane open / close"),
            ("p", "profile pane open / close"),
            ("v", "second talk pane, pinned"),
            ("=", "default layout back"),
            ("o O", "new agent in this section / new section"),
            ("C", "start a quick chat"),
            ("w", "open a pane of your own: atm-chat-NAME on PATH"),
            (":q", "quit this pane (or :quit)"),
            (":qa", "quit chat in this window (or :qall)"),
        ];
        let (first, last) = match self.part {
            Part::Agents(_) => (agents::HELP, NO_KEYS),
            Part::Talk(_) => (talk::HELP, talk::HELP_WRITING),
            Part::Trace(_) => (trace::HELP, NO_KEYS),
            Part::Profile(_) => (profile::HELP, NO_KEYS),
        };
        first
            .iter()
            .chain(before)
            .chain(find)
            .chain(after)
            .chain(last)
            .flat_map(|&(k, what)| {
                let rows = wrap(what, width_.saturating_sub(11).max(8));
                rows.into_iter().enumerate().map(move |(i, row)| {
                    let key = if i == 0 { k } else { "" };
                    Line::from(vec![
                        Span::styled(format!("{key:<10} "), BOLD),
                        Span::raw(row),
                    ])
                })
            })
            .collect()
    }

    /// The panes of his own on offer, the selected one marked.
    pub fn pick_body(&self, width_: usize) -> Vec<Line<'static>> {
        let Mode::Pick(names, at) = &self.common.mode else {
            return Vec::new();
        };
        let mut rows = vec![Line::styled(
            fit("open a pane (atm-chat-NAME):", width_),
            DIM,
        )];
        for (i, name) in names.iter().enumerate() {
            let style = if i == *at {
                BOLD.add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            rows.push(Line::styled(fit(&format!(" {name}"), width_), style));
        }
        rows
    }

    /// A `:` command's output: the command, what it printed (errors in red), and how it ended.
    pub fn output_body(&self, width_: usize) -> Vec<Line<'static>> {
        let Some(ran) = &self.ran else {
            return Vec::new();
        };
        let mut rows = vec![Line::styled(fit(&format!(":{}", ran.line), width_), BOLD)];
        for (line, err) in &ran.output {
            let style = if *err { RED } else { Style::default() };
            rows.extend(
                wrap(line, width_)
                    .into_iter()
                    .map(|r| Line::styled(r, style)),
            );
        }
        rows.push(match &ran.ended {
            None => Line::styled(fit("running… Esc stops", width_), DIM),
            Some(Ok(())) => Line::styled(fit("done", width_), DIM),
            Some(Err(how)) => Line::styled(fit(how, width_), RED),
        });
        rows
    }
}

/// Keep the tail of a prompt in view and reserve one terminal cell for the cursor, even when unfocused.
pub(super) fn prompt(prefix: &str, text: &str, width_: usize) -> Span<'static> {
    let shown = clean(&format!("{prefix}{text}")).replace('\n', " ");
    let room = width_.saturating_sub(1);
    let mut used = 0;
    let mut start = shown.len();
    for (at, ch) in shown.char_indices().rev() {
        used += width(ch.encode_utf8(&mut [0; 4]));
        if used > room {
            break;
        }
        start = at;
    }
    Span::styled(shown.get(start..).unwrap_or_default().to_owned(), BOLD)
}

/// Draws a part: its title, its body (or an overlay over it), the part's own rows below the body, and the last row.
/// The parts share the same inset; talk places its own body and composer in it.
pub fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    let width = area.width as usize;
    let now = now_ms();
    let (mut below, input_cursor) = match &app.part {
        Part::Talk(t) => t.below(&app.common, width, area.height as usize, now),
        _ => (Vec::new(), None),
    };
    let mut heights: Vec<u16> = below.iter().map(|rows| rows.len() as u16).collect();
    heights.push(1); // the footer, whose profile hint depends on what fits in the body
    let (title, body, rects) = rows_of(area, 1, &heights);
    frame.render_widget(Paragraph::new(app.title(width)), title);
    app.common.height = body.height as usize;
    // An overlay covers the part's body and its mouse targets.
    app.agent_hits = None;
    app.message_rows = MessageRows::default();
    app.draft_area = Rect::default();
    app.links.clear();
    app.cuts.clear();
    let inner = inset(body);
    let uncovered = !overlay(app, frame, inner);
    let mut more_below = 0;
    if uncovered {
        match &mut app.part {
            Part::Agents(list) => app.agent_hits = Some(list.draw(&app.common, frame, body, now)),
            Part::Talk(t) => {
                (app.links, app.cuts, app.message_rows) = t.draw(&app.common, frame, body);
                if !body.is_empty() {
                    more_below = t.scroll;
                }
                if let Some(gap) = below
                    .first_mut()
                    .and_then(|rows| rows.first_mut())
                    .filter(|_| !body.is_empty())
                {
                    *gap = t.gap(width);
                }
            }
            Part::Trace(t) => t.draw(&app.common, frame, inner),
            Part::Profile(p) => more_below = p.draw(&app.common, frame, inner),
        }
    }
    let footer_width = usize::from(inner.width);
    let (footer, footer_cursor) = if more_below == 0 {
        app.footer(footer_width)
    } else {
        app.footer_with_hidden_rows(footer_width, more_below)
    };
    below.push(vec![footer]);
    let last = rects.len().saturating_sub(1);
    for (i, (rect, rows)) in rects.into_iter().zip(below).enumerate() {
        let (rect, cursor) = if i == last {
            (inset(rect), footer_cursor.map(|x| Position::new(x, 0)))
        } else if i + 1 == last {
            if uncovered && app.kind() == Kind::Talk {
                app.draft_area = inset(rect);
            }
            (rect, input_cursor)
        } else {
            (rect, None)
        };
        frame.render_widget(Paragraph::new(rows), rect);
        if let Some(relative) =
            cursor.filter(|p| app.common.terminal_focused && p.x < rect.width && p.y < rect.height)
        {
            frame.set_cursor_position(Position::new(rect.x + relative.x, rect.y + relative.y));
        }
    }
    // What a drag can copy is what this frame shows; the selection is lit on top of it.
    app.screen = copy::snapshot(frame.buffer_mut(), &app.cuts);
    if let Some(selection) = &app.selection {
        copy::paint(frame.buffer_mut(), &app.screen, selection);
    }
}

/// The margin on each side; narrow panes give their space back to the text.
pub fn margin(width: usize) -> usize {
    match width {
        0..=23 => 0,
        24..=39 => 1,
        _ => 2,
    }
}

pub(super) fn inset(area: Rect) -> Rect {
    let pad = margin(area.width as usize) as u16;
    Rect {
        x: area.x + pad,
        width: area.width - 2 * pad,
        ..area
    }
}

/// Draws the key help, the panes to open or a `:` command's output over a part's body; false when none is open.
fn overlay(app: &mut App, frame: &mut Frame, body: Rect) -> bool {
    match app.common.mode {
        Mode::Help => {
            let rows = app.help_body(body.width as usize);
            // A body that grew, or a help that got shorter, leaves no blank rows under the last key.
            app.help_last = rows.len().saturating_sub(body.height as usize);
            app.help_top = app.help_top.min(app.help_last);
            let shown: Vec<Line> = rows.into_iter().skip(app.help_top).collect();
            frame.render_widget(Paragraph::new(shown), body);
        }
        Mode::Usage => {
            let rows = app.usage.body(body.width as usize, &jiff::Zoned::now());
            frame.render_widget(Paragraph::new(rows), body);
        }
        Mode::Pick(..) => {
            frame.render_widget(Paragraph::new(app.pick_body(body.width as usize)), body)
        }
        Mode::ConfirmSeat(ref proposal) => {
            let rows: Vec<_> = proposal
                .details()
                .into_iter()
                .flat_map(|line| wrap(&line, usize::from(body.width).max(1)))
                .map(Line::from)
                .collect();
            frame.render_widget(Paragraph::new(rows), body);
        }
        Mode::Output => {
            let rows = app.output_body(body.width as usize);
            let scroll = app.ran.as_ref().map_or(0, |r| r.scroll);
            let kept = bottom(frame, body, rows, scroll);
            if let Some(r) = &mut app.ran {
                r.scroll = kept;
            }
        }
        _ => return false,
    }
    true
}

/// `rows` shown in `area`, the newest at the bottom, `scroll` rows up from it. Returns the scroll actually used.
pub fn bottom(frame: &mut Frame, area: Rect, rows: Vec<Line<'static>>, scroll: usize) -> usize {
    let height = area.height as usize;
    let scroll = scroll.min(rows.len().saturating_sub(height));
    let end = rows.len().saturating_sub(scroll);
    let start = end.saturating_sub(height);
    let shown: Vec<Line> = rows.into_iter().skip(start).take(end - start).collect();
    let pad = height.saturating_sub(shown.len()) as u16;
    let area = Rect {
        y: area.y + pad,
        height: area.height - pad,
        ..area
    };
    frame.render_widget(Paragraph::new(shown), area);
    scroll
}

/// Splits `area` into rows of the given heights from the top; the body takes what is left.
fn rows_of(area: Rect, top: u16, bottom_rows: &[u16]) -> (Rect, Rect, Vec<Rect>) {
    let below: u16 = bottom_rows.iter().sum();
    let top_rect = Rect {
        height: top.min(area.height),
        ..area
    };
    let body_h = area.height.saturating_sub(top + below);
    let body = Rect {
        y: area.y + top_rect.height,
        height: body_h,
        ..area
    };
    let mut y = body.y + body_h;
    let mut rects = Vec::new();
    for h in bottom_rows {
        let h = (*h).min((area.y + area.height).saturating_sub(y));
        rects.push(Rect {
            y,
            height: h,
            ..area
        });
        y += h;
    }
    (top_rect, body, rects)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::fixtures::{alt, app, key, message, status, text, working};
    use ratatui::{backend::TestBackend, Terminal};

    const LEFT: MouseEventKind = MouseEventKind::Down(MouseButton::Left);

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn painted(a: &mut App, width: u16, height: u16) {
        Terminal::new(TestBackend::new(width, height))
            .unwrap()
            .draw(|frame| draw(a, frame))
            .unwrap();
    }

    fn talk_footer_row(a: &mut App, cols: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(cols, 15)).unwrap();
        term.draw(|frame| draw(a, frame)).unwrap();
        let row: String = (0..cols)
            .map(|x| term.backend().buffer()[(x, 14)].symbol())
            .collect();
        row.trim().into()
    }

    fn talk_with_history(body: &str) -> App {
        let mut a = app(Kind::Talk);
        a.update(Update::Message(
            "chief".into(),
            message("m1", "chief", "@me", body),
        ));
        a
    }

    #[test]
    fn talk_more_below_tracks_the_drawn_scroll() {
        let mut a = talk_with_history(&"batch report\n".repeat(30));
        let newest = "NORMAL  j k pick a message · ? keys";
        let up = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let down = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(talk_footer_row(&mut a, 99), newest);
        a.key(up);
        assert_eq!(
            talk_footer_row(&mut a, 99),
            "NORMAL  more below · G newest · j k pick a message · ? keys"
        );
        assert_eq!(
            talk_footer_row(&mut a, 40),
            "NORMAL  more below · G newest · j k…"
        );
        a.key(down);
        assert_eq!(talk_footer_row(&mut a, 99), newest);
        a.key(up);
        assert!(talk_footer_row(&mut a, 99).contains("more below"));
        a.key(key(KeyCode::Char('G')));
        assert_eq!(talk_footer_row(&mut a, 99), newest);

        let mut short = talk_with_history("only one report");
        talk_footer_row(&mut short, 99);
        short.key(up);
        assert_eq!(talk_footer_row(&mut short, 99), newest);
    }

    #[test]
    fn talk_more_below_fits_with_picked_keys_but_yields_to_notices() {
        let mut a = talk_with_history(&"batch report\n".repeat(30));
        talk_footer_row(&mut a, 99);
        a.key(key(KeyCode::Char('k')));
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(
            talk_footer_row(&mut a, 99),
            "NORMAL  more below · G newest · r reply · y copy · j k another · Esc lets go"
        );
        assert_eq!(
            talk_footer_row(&mut a, 75),
            "NORMAL  more below · G newest · r reply · y copy · j k another · Esc l…"
        );
        assert_eq!(
            talk_footer_row(&mut a, 40),
            "NORMAL  more below · G newest · r r…"
        );
        for said in [Ok("copied m1".into()), Err("could not copy m1".into())] {
            let notice = match &said {
                Ok(notice) | Err(notice) => notice,
            };
            let expected = format!("NORMAL  {notice}");
            a.common.said = Some(said);
            assert_eq!(talk_footer_row(&mut a, 40), expected);
        }
        a.common.said = None;
        a.common.mode = Mode::Insert;
        let insert = talk_footer_row(&mut a, 99);
        assert!(insert.starts_with("INSERT  Enter replies to m1"));
        assert!(!insert.contains("more below"));
    }

    fn set_summary(a: &mut App, summary: &str) {
        let id = a.common.agent().unwrap().to_owned();
        a.common
            .agents
            .iter_mut()
            .find(|s| s.id == id)
            .unwrap()
            .summary = summary.into();
    }

    #[test]
    fn talk_title_shows_a_dim_summary_only_when_nonblank() {
        let mut a = app(Kind::Talk);
        let without = a.title(60);
        set_summary(&mut a, "Runs the project and the other leads");
        let title = a.title(60);
        assert_eq!(
            text(&title),
            "─ chief · Runs the project and the other leads ─── follows ─"
        );
        assert!(title
            .spans
            .iter()
            .any(|s| s.content.starts_with(" · Runs") && s.style == DIM));
        for blank in ["", "  \t\n  "] {
            set_summary(&mut a, blank);
            assert_eq!(a.title(60), without);
        }
    }

    #[test]
    fn talk_title_cuts_the_summary_before_the_follow_marker_or_name() {
        let mut a = app(Kind::Talk);
        set_summary(&mut a, "Runs the project and the other leads");
        for (cols, expected) in [
            (34, "─ chief · Runs the … ─── follows ─"),
            (33, "─ chief · Runs the… ─── follows ─"),
            (21, "─ chief ─── follows ─"),
            (20, "─ chief ────────────"),
            (7, "─ chi… "),
        ] {
            assert_eq!(text(&a.title(cols)), expected, "{cols} columns");
        }
        a.common.pinned = Some("chief".into());
        assert_eq!(text(&a.title(20)), "─ chief ─── pinned ─");
    }

    #[test]
    fn talk_title_sanitizes_and_clips_long_wide_summaries() {
        let mut a = app(Kind::Talk);
        a.common.pinned = Some("chief".into());
        set_summary(
            &mut a,
            &format!("東京\ncheck\tpaths\x1b {}", "界".repeat(1_000)),
        );
        let title = text(&a.title(49));
        assert_eq!(title, "─ chief · 東京 check paths� 界界界… ──── pinned ─");
        assert_eq!(width(&title), 49);
    }

    #[test]
    fn talk_more_below_keeps_the_pending_edit_hint() {
        let mut a = talk_with_history(&"batch report\n".repeat(30));
        a.update(Update::Message(
            "chief".into(),
            message("m42", "@me", "chief", "a follow-up"),
        ));
        a.common
            .agents
            .iter_mut()
            .find(|s| s.id == "chief")
            .unwrap()
            .untaken
            .push("m42".into());
        talk_footer_row(&mut a, 84);
        for keypress in [KeyCode::Char('k'), KeyCode::Char('e'), KeyCode::Esc] {
            a.key(key(keypress));
        }
        a.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(
            talk_footer_row(&mut a, 84),
            "NORMAL  more below · G newest · editing m42 · i back to the box · Esc drops the…"
        );
    }

    #[test]
    fn talk_shows_an_update_result_once_without_an_agent() {
        let mut talk = App::new(Kind::Talk, None, true);
        let line = "atm 9.9.9 (0123456789ab) live";
        let result = |id: &str| atm_protocol::StatusLine {
            last_update: Some(line.into()),
            last_update_run: Some(id.into()),
            ..Default::default()
        };
        talk.update(Update::Status(result("before-chat")));
        assert!(
            !text(&talk.footer(80).0).contains(line),
            "the first status is only a baseline"
        );
        talk.update(Update::Status(result("second")));
        talk.switched(); // A tmux window can change focus while the result is visible.
        assert_eq!(text(&talk.footer(80).0), line);
        talk.key(key(KeyCode::Esc));
        talk.update(Update::Status(Default::default()));
        talk.update(Update::Status(result("second")));
        assert!(!text(&talk.footer(80).0).contains(line));
        // The stream can go straight from one outcome to another with the same text.
        talk.update(Update::Status(result("fast-third")));
        assert_eq!(text(&talk.footer(80).0), line);
    }

    #[test]
    fn list_clicks_use_the_visible_rows_when_the_list_has_scrolled() {
        for in_tmux in [false, true] {
            let mut a = App::new(Kind::Agents, None, in_tmux);
            let mut worker = status("worker", working(0, "a second row"));
            worker.lead = Some("core".into());
            let mut tail = status("tail", Work::Idle);
            tail.lead = Some("core".into());
            a.update(Update::Status(atm_protocol::StatusLine {
                agents: vec![
                    status("first", Work::Idle),
                    status("second", Work::Idle),
                    status("core", working(0, "working")),
                    worker,
                    tail,
                ],
                ..atm_protocol::StatusLine::default()
            }));
            a.common.focus = Some("core".into());
            painted(&mut a, 32, 8);
            // Two agents scrolled out. The first visible rows are a blank and the section heading.
            for row in [1, 2] {
                assert!(a.mouse(mouse(LEFT, 1, row)).is_empty());
            }
            // Clicking the already selected agent still opens its draft in tmux.
            for (row, id) in [(3, "core"), (4, "core"), (5, "worker"), (6, "worker")] {
                let mut expected = vec![Effect::Focus(id.into())];
                if in_tmux {
                    expected.push(Effect::GoTalk { insert: true });
                }
                for column in [0, 1, 30, 31] {
                    assert_eq!(
                        a.mouse(mouse(LEFT, column, row)),
                        expected,
                        "{column},{row}"
                    );
                    assert_eq!(a.common.said, None);
                }
            }
        }
    }

    #[test]
    fn list_clicks_skip_chrome_headings_and_empty_space_at_every_column() {
        let mut a = app(Kind::Agents);
        a.common.agents.truncate(1);
        a.common.agents[0].lead = Some("core".into());
        painted(&mut a, 32, 8);
        for column in [0, 1, 30, 31] {
            for row in [0, 1, 3, 4, 7, 8] {
                assert!(
                    a.mouse(mouse(LEFT, column, row)).is_empty(),
                    "{column},{row}"
                );
            }
        }
        assert!(a.mouse(mouse(LEFT, 32, 2)).is_empty());
        a.common.agents.clear();
        painted(&mut a, 32, 8);
        for column in [0, 1, 30, 31] {
            assert!(a.mouse(mouse(LEFT, column, 1)).is_empty()); // "no agents running"
        }
        assert!(a.mouse(mouse(MouseEventKind::ScrollDown, 1, 1)).is_empty());
    }

    #[test]
    fn the_list_wheel_moves_like_j_and_k_one_agent_per_notch() {
        for in_tmux in [false, true] {
            let mut a = app(Kind::Agents);
            a.common.in_tmux = in_tmux;
            a.common.focus = Some("designer3".into());
            painted(&mut a, 32, 8);
            for (wheel, key_code, id) in [
                (MouseEventKind::ScrollUp, 'k', "chief"),
                (MouseEventKind::ScrollDown, 'j', "reviewer"),
            ] {
                for column in [0, 1, 30, 31] {
                    a.key(key(KeyCode::Char('4')));
                    let effects = a.mouse(mouse(wheel, column, 2));
                    assert_eq!(effects, [Effect::Focus(id.into())]);
                    assert_eq!(effects, a.key(key(KeyCode::Char(key_code))));
                }
            }
            for (column, row) in [(0, 0), (32, 2), (31, 7)] {
                assert!(a
                    .mouse(mouse(MouseEventKind::ScrollDown, column, row))
                    .is_empty());
            }
        }
    }

    #[test]
    fn the_agents_mouse_does_not_answer_cancel_or_move_a_stop_question() {
        for stop in ['d', 's'] {
            let mut a = app(Kind::Agents);
            a.common.agents[1].lead = Some("chief".into());
            painted(&mut a, 32, 8);
            a.key(key(KeyCode::Char('d')));
            assert!(a.key(key(KeyCode::Char(stop))).is_empty());
            let question = a.common.mode.clone();
            let Mode::ConfirmStop(ids) = &question else {
                panic!("no stop question")
            };
            for event in [LEFT, MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
                assert!(a.mouse(mouse(event, 1, 4)).is_empty());
                assert_eq!(a.common.mode, question);
                assert_eq!(a.common.focus.as_deref(), Some("chief"));
            }
            assert_eq!(
                a.key(key(KeyCode::Char('y'))),
                ids.iter()
                    .cloned()
                    .map(Effect::StopAgent)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// The screen's rows after a draw, without the margins.
    fn shown(a: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|frame| draw(a, frame)).unwrap();
        let buffer = term.backend().buffer();
        (0..height)
            .map(|y| {
                let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                row.trim().to_owned()
            })
            .collect()
    }

    /// The help's rows at this screen width, as `shown` gives them.
    fn help_rows(a: &App, width: u16) -> Vec<String> {
        let inner = usize::from(width) - 2 * margin(usize::from(width));
        let text = |line: Line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        a.help_body(inner)
            .into_iter()
            .map(|line| text(line).trim().to_owned())
            .collect()
    }

    /// The help rows the body shows: the first and the last, as their places in the whole help. Under the help's
    /// last row the body is blank. The whole body is matched, so two help rows alike cannot hide a wrong place.
    fn help_window(a: &mut App, width: u16, height: u16) -> (usize, usize) {
        let screen = shown(a, width, height);
        let all = help_rows(a, width);
        let body = screen.get(1..1 + a.common.height).unwrap();
        let rows_from = |top: usize| body.len().min(all.len() - top);
        let tops: Vec<usize> = (0..all.len())
            .filter(|&top| {
                let rows = rows_from(top);
                body[..rows] == all[top..top + rows] && body[rows..].iter().all(String::is_empty)
            })
            .collect();
        let [top] = tops[..] else {
            panic!("the body is not one place in the help, but {tops:?}: {body:?}")
        };
        (top, top + rows_from(top) - 1)
    }

    const KINDS: [Kind; 4] = [Kind::Agents, Kind::Talk, Kind::Trace, Kind::Profile];
    const SCROLLS: &str = "HELP  j k scroll · Esc closes";

    #[test]
    fn a_help_longer_than_the_body_scrolls_to_its_last_row_and_no_further() {
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for kind in KINDS {
            let mut a = app(kind);
            a.help();
            let (width, height) = (60, 12);
            assert_eq!(help_window(&mut a, width, height).0, 0, "{kind:?}");
            assert_eq!(shown(&mut a, width, height).last().unwrap(), SCROLLS);
            // The words fit the narrowest part, where the help is the one that scrolls.
            assert_eq!(shown(&mut a, 33, height).last().unwrap(), SCROLLS);
            assert_eq!(help_window(&mut a, width, height).0, 0);
            let half = (a.common.height / 2).max(1);
            let last = help_rows(&a, width).len() - 1;
            assert!(
                last >= a.common.height + half + 2,
                "{kind:?}: a help worth scrolling"
            );
            for (code, top) in [
                (key(KeyCode::Char('j')), 1),
                (key(KeyCode::Down), 2),
                (key(KeyCode::Char('k')), 1),
                (key(KeyCode::Up), 0),
                (key(KeyCode::Char('k')), 0),
                (ctrl('u'), 0),
                (ctrl('d'), half),
                (key(KeyCode::Char('j')), half + 1),
                (ctrl('u'), 1),
            ] {
                assert!(a.key(code).is_empty());
                assert_eq!(a.common.mode, Mode::Help, "{kind:?} {code:?}");
                assert_eq!(
                    help_window(&mut a, width, height).0,
                    top,
                    "{kind:?} {code:?}"
                );
            }
            // To the end: the last key is drawn in the body's last row, and nothing moves past it.
            for code in [ctrl('d'), key(KeyCode::Char('j')), key(KeyCode::Down)] {
                for _ in 0..last {
                    a.key(code);
                }
                assert_eq!(
                    help_window(&mut a, width, height).1,
                    last,
                    "{kind:?} {code:?}"
                );
                assert_eq!(a.common.mode, Mode::Help);
            }
            // One row back from the end is one row back: the keys past the end were not counted.
            a.key(key(KeyCode::Char('k')));
            assert_eq!(help_window(&mut a, width, height).1, last - 1, "{kind:?}");
            assert_eq!(shown(&mut a, width, height).last().unwrap(), SCROLLS);
            // Any other key closes it, and `?` opens it at the top again.
            assert!(a.key(key(KeyCode::Char('g'))).is_empty());
            assert_eq!(a.common.mode, Mode::Normal, "{kind:?}");
            a.help();
            assert_eq!(help_window(&mut a, width, height).0, 0, "{kind:?}");
        }
    }

    #[test]
    fn the_scrolling_keys_held_with_another_modifier_close_the_help() {
        let with = |code, modifiers| KeyEvent::new(code, modifiers);
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for kind in KINDS {
            for code in [
                with(KeyCode::Char('d'), ctrl_alt),
                with(KeyCode::Char('u'), ctrl_alt),
                with(
                    KeyCode::Char('d'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                with(KeyCode::Down, KeyModifiers::SHIFT),
                with(KeyCode::Up, KeyModifiers::SHIFT),
                with(KeyCode::Char('j'), KeyModifiers::SHIFT),
                with(KeyCode::Char('k'), KeyModifiers::ALT),
                with(KeyCode::Char('j'), KeyModifiers::CONTROL),
                key(KeyCode::Char('d')),
            ] {
                let mut a = app(kind);
                a.help();
                assert_eq!(shown(&mut a, 60, 12).last().unwrap(), SCROLLS);
                assert!(a.key(code).is_empty());
                assert_eq!(a.common.mode, Mode::Normal, "{kind:?} {code:?}");
            }
        }
    }

    #[test]
    fn a_help_that_fits_closes_on_any_key_as_before() {
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for kind in KINDS {
            for code in [
                key(KeyCode::Char('j')),
                key(KeyCode::Up),
                ctrl('d'),
                key(KeyCode::Char('x')),
            ] {
                let mut a = app(kind);
                a.help();
                let (width, height) = (60, 80);
                let rows = help_rows(&a, width).len();
                assert_eq!(help_window(&mut a, width, height), (0, rows - 1));
                assert!(rows <= a.common.height, "{kind:?}: it fits");
                assert_eq!(
                    shown(&mut a, width, height).last().unwrap(),
                    "HELP  any key closes"
                );
                assert!(a.key(code).is_empty());
                assert_eq!(a.common.mode, Mode::Normal, "{kind:?} {code:?}");
            }
        }
    }

    #[test]
    fn a_resize_keeps_the_scrolled_help_full_and_one_that_now_fits_closes_on_any_key() {
        for kind in KINDS {
            let mut a = app(kind);
            a.help();
            let last = help_rows(&a, 60).len() - 1;
            shown(&mut a, 60, 12);
            for _ in 0..last {
                a.key(key(KeyCode::Char('j')));
            }
            assert_eq!(help_window(&mut a, 60, 12).1, last);
            // Taller, and still too short for all of it: no blank rows under the last key.
            assert_eq!(help_window(&mut a, 60, 20).1, last, "{kind:?}");
            // Tall enough for all of it: the whole help, the old words, and j closes it.
            assert_eq!(help_window(&mut a, 60, 80).0, 0, "{kind:?}");
            assert_eq!(
                shown(&mut a, 60, 80).last().unwrap(),
                "HELP  any key closes"
            );
            a.key(key(KeyCode::Char('j')));
            assert_eq!(a.common.mode, Mode::Normal, "{kind:?}");
        }
    }

    #[test]
    fn the_wheel_scrolls_the_talk_parts_help_and_not_the_messages_under_it() {
        let mut a = app(Kind::Talk);
        a.help();
        shown(&mut a, 60, 12);
        assert!(a.mouse(mouse(MouseEventKind::ScrollDown, 5, 3)).is_empty());
        assert_eq!(help_window(&mut a, 60, 12).0, WHEEL_ROWS as usize);
        assert!(a.mouse(mouse(MouseEventKind::ScrollUp, 5, 3)).is_empty());
        assert!(a.mouse(mouse(MouseEventKind::ScrollUp, 5, 3)).is_empty());
        assert_eq!(help_window(&mut a, 60, 12).0, 0);
        assert_eq!(a.common.mode, Mode::Help);
    }

    #[test]
    fn list_prompts_overlays_and_trace_ignore_mouse_events_entirely() {
        for (kind, mode) in [
            (Kind::Agents, Mode::Jump("ch".into())),
            (Kind::Agents, Mode::Command("status".into())),
            (
                Kind::Agents,
                Mode::Pick(vec!["one".into(), "two".into()], 0),
            ),
            (Kind::Agents, Mode::Output),
            (Kind::Agents, Mode::Help),
            (Kind::Agents, Mode::Insert),
            (
                Kind::Agents,
                Mode::Dictate {
                    id: 1,
                    recording: None,
                },
            ),
            (Kind::Trace, Mode::Normal),
        ] {
            let mut a = app(kind);
            painted(&mut a, 32, 8);
            a.common.mode = mode.clone();
            a.common.say("keep this");
            a.prefix = Some('d');
            a.count = Some(2);
            for event in [
                LEFT,
                MouseEventKind::ScrollUp,
                MouseEventKind::ScrollDown,
                MouseEventKind::Drag(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                assert!(a.mouse(mouse(event, 1, 2)).is_empty(), "{kind:?} {mode:?}");
                assert_eq!(a.common.mode, mode);
                assert_eq!(a.common.focus.as_deref(), Some("chief"));
                assert_eq!(
                    a.common.said.as_ref().unwrap().as_ref().unwrap_err(),
                    "keep this"
                );
                assert_eq!(a.prefix, Some('d'));
                assert_eq!(a.count, Some(2));
            }
        }
    }

    #[test]
    fn list_drags_releases_and_ctrl_clicks_leave_even_pending_keys_alone() {
        let mut a = app(Kind::Agents);
        painted(&mut a, 32, 8);
        a.common.say("keep this");
        a.prefix = Some('d');
        a.count = Some(2);
        for event in [
            MouseEvent {
                modifiers: KeyModifiers::CONTROL,
                ..mouse(LEFT, 1, 2)
            },
            mouse(MouseEventKind::Drag(MouseButton::Left), 1, 2),
            mouse(MouseEventKind::Up(MouseButton::Left), 1, 2),
        ] {
            assert!(a.mouse(event).is_empty());
            assert!(a.common.said.is_some());
            assert_eq!(a.prefix, Some('d'));
            assert_eq!(a.count, Some(2));
        }
        for event in [
            MouseEvent {
                modifiers: KeyModifiers::SHIFT,
                ..mouse(LEFT, 1, 2)
            },
            mouse(MouseEventKind::Down(MouseButton::Right), 1, 2),
        ] {
            assert!(a.mouse(event).is_empty());
        }
    }

    #[test]
    fn a_list_press_or_wheel_clears_the_normal_footer_and_prefixes() {
        for (event, row) in [(LEFT, 2), (LEFT, 5), (MouseEventKind::ScrollDown, 2)] {
            let mut a = app(Kind::Agents);
            painted(&mut a, 32, 8);
            a.common.say("old words");
            a.stopping = Some(Stopping {
                remaining: 0,
                stopped: 1,
                single: Some("tester".into()),
                failure: None,
                schedules: None,
            });
            a.prefix = Some('d');
            a.count = Some(3);
            a.mouse(mouse(event, 1, row));
            assert_eq!(a.common.said, None);
            assert!(a.stopping.is_none());
            assert_eq!(a.prefix, None);
            assert_eq!(a.count, None);
        }
    }

    #[test]
    fn talk_does_not_open_a_history_stream_for_a_person() {
        let mut a = App::new(Kind::Talk, None, true);
        a.common.focus = Some("@guest".into());
        assert_eq!(a.streams(), [Stream::Status]);
        a.common.focus = Some("miro".into());
        assert!(
            matches!(a.streams().as_slice(), [Stream::Status, Stream::History(id, _)] if id == "miro")
        );
    }

    #[test]
    fn colon_quit_aliases_close_a_pane_or_the_chat_without_running_atm() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            for (command, effect) in [
                ("q", Effect::Quit),
                ("quit", Effect::Quit),
                ("  quit  ", Effect::Quit),
                ("qa", Effect::QuitChat),
                ("qall", Effect::QuitChat),
            ] {
                assert_eq!(typed(&mut a, command), [effect], "{kind:?}: {command}");
                assert!(a.ran.is_none());
            }
            assert!(matches!(
                typed(&mut a, "quit extra").as_slice(),
                [Effect::Run(..)]
            ));
        }
    }

    #[test]
    fn the_same_keys_mean_the_same_in_every_part() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            // J goes back (wrapping round to the last), K forward: the reverse of j and k.
            assert_eq!(
                a.key(key(KeyCode::Char('J'))),
                [Effect::Focus("reviewer".into())],
                "{kind:?}"
            );
            assert_eq!(
                a.key(key(KeyCode::Char('K'))),
                [Effect::Focus("designer3".into())],
                "{kind:?}"
            );
            assert_eq!(
                a.key(key(KeyCode::Char('s'))),
                [Effect::Interrupt("chief".into())],
                "{kind:?}"
            );
            assert_eq!(
                a.key(key(KeyCode::Char('t'))),
                [Effect::ToggleTrace],
                "{kind:?}"
            );
            assert_eq!(
                a.key(key(KeyCode::Char('='))),
                [Effect::DefaultLayout],
                "{kind:?}"
            );
            assert_eq!(
                a.key(key(KeyCode::Char('v'))),
                [Effect::SecondTalk("chief".into())],
                "{kind:?}"
            );
            assert!(a.key(key(KeyCode::Char('q'))).is_empty(), "{kind:?}");
            assert_eq!(a.common.mode, Mode::Normal);
            assert_eq!(
                a.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                [Effect::Quit],
                "{kind:?}"
            );
            a.key(key(KeyCode::Char('f')));
            for c in "rev".chars() {
                a.key(key(KeyCode::Char(c)));
            }
            assert_eq!(
                a.key(key(KeyCode::Enter)),
                [Effect::Focus("reviewer".into())],
                "{kind:?}"
            );
            if kind != Kind::Talk {
                a.key(key(KeyCode::Char('/')));
                for c in "rev".chars() {
                    a.key(key(KeyCode::Char(c)));
                }
                assert_eq!(
                    a.key(key(KeyCode::Enter)),
                    [Effect::Focus("reviewer".into())],
                    "{kind:?}"
                );
            }
        }
    }

    #[test]
    fn n_and_shift_n_count_other_agents_that_need_you_in_drawn_order() {
        let mut chief = status("chief", Work::Idle);
        chief.unseen = 1;
        let mut designer = status("designer3", Work::Idle);
        designer.lead = Some("chief".into());
        designer.blocked.push("m1".into());
        let mut reviewer = status("reviewer", working(0, "reading"));
        reviewer.lead = Some("chief".into());
        let mut maths = status("maths-tutor", Work::Idle);
        maths.unseen = 1;
        let mut reporter = status("reporter", Work::Idle);
        reporter.unseen = 40;
        let statuses = [reviewer, designer, chief, maths, reporter];
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace, Kind::Profile] {
            let mut a = app(kind);
            a.update(Update::Status(atm_protocol::StatusLine {
                agents: statuses.to_vec(),
                ..Default::default()
            }));
            // Drawn order: maths-tutor, reporter, chief, reviewer, designer3.
            for (from, keys, to) in [
                ("chief", "n", "designer3"),
                ("chief", "N", "reporter"),
                ("designer3", "n", "maths-tutor"),
                ("maths-tutor", "N", "designer3"),
                ("chief", "3n", "reporter"),
                ("chief", "3N", "designer3"),
                ("chief", "4n", "designer3"),
            ] {
                a.common.focus = Some(from.into());
                let mut effects = Vec::new();
                for c in keys.chars() {
                    effects.extend(a.key(key(KeyCode::Char(c))));
                }
                assert_eq!(effects, [Effect::Focus(to.into())], "{kind:?}: {keys}");
                assert_eq!(a.count, None);
            }
        }
    }

    #[test]
    fn n_and_shift_n_say_when_only_the_selected_agent_needs_you() {
        let mut a = app(Kind::Agents);
        a.common.agents[0].unseen = 1;
        for c in ['n', 'N'] {
            assert!(a.key(key(KeyCode::Char(c))).is_empty());
            assert_eq!(a.common.agent(), Some("chief"));
            assert_eq!(a.common.said, Some(Ok("no other agent needs you".into())));
        }
    }

    #[test]
    fn attention_keys_follow_the_same_focus_path_as_j_and_k() {
        let mut a = app(Kind::Talk);
        a.common.agents[1].unseen = 1;
        for (in_tmux, pin) in [
            (true, Some("designer3")),
            (false, None),
            (false, Some("designer3")),
        ] {
            a.common.in_tmux = in_tmux;
            a.common.pinned = pin.map(str::to_owned);
            let expected = a.key(key(KeyCode::Char('K')));
            let notice = a.common.said.clone();
            assert_eq!(a.key(key(KeyCode::Char('n'))), expected);
            assert_eq!(a.common.said, notice);
        }
        a.key(key(KeyCode::Char('f')));
        for c in ['n', 'N'] {
            assert!(a.key(key(KeyCode::Char(c))).is_empty());
        }
        assert_eq!(a.common.mode, Mode::Jump("nN".into()));
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Char('/')));
        for c in ['n', 'N'] {
            assert!(a.key(key(KeyCode::Char(c))).is_empty());
        }
        assert_eq!(a.common.mode, Mode::Search("nN".into()));
    }

    #[test]
    fn outside_tmux_layout_actions_say_they_need_it() {
        let mut a = app(Kind::Agents);
        a.common.in_tmux = false;
        assert!(a.key(key(KeyCode::Char('t'))).is_empty());
        assert_eq!(a.common.said, Some(Err("layout actions need tmux".into())));
        // The primitives still work.
        assert_eq!(
            a.key(key(KeyCode::Char('s'))),
            [Effect::Interrupt("chief".into())]
        );
    }

    fn typed(a: &mut App, line: &str) -> Vec<Effect> {
        assert!(a.key(key(KeyCode::Char(':'))).is_empty());
        for c in line.chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.key(key(KeyCode::Enter))
    }

    #[test]
    fn colon_runs_an_atm_command_in_every_part() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            assert_eq!(
                typed(&mut a, r#"send % "it's done""#),
                [Effect::Run(
                    1,
                    vec!["send".into(), "chief".into(), "it's done".into()]
                )],
                "{kind:?}"
            );
            assert_eq!(a.common.mode, Mode::Normal);
        }
        let mut a = app(Kind::Talk);
        assert!(typed(&mut a, "!ls").is_empty());
        assert!(matches!(&a.common.said, Some(Err(e)) if e.contains("not the shell")));
        assert!(typed(&mut a, "chat").is_empty(), "atm chat needs a pane");
        // Esc leaves the line without running it; an empty line runs nothing.
        a.key(key(KeyCode::Char(':')));
        a.key(key(KeyCode::Char('x')));
        assert!(a.key(key(KeyCode::Esc)).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert!(typed(&mut a, "  ").is_empty());
    }

    #[test]
    fn the_arrows_move_the_agents_list_as_j_and_k_do() {
        for (down, up) in [
            (KeyCode::Char('j'), KeyCode::Char('k')),
            (KeyCode::Down, KeyCode::Up),
        ] {
            let mut a = app(Kind::Agents);
            assert_eq!(a.key(key(down)), [Effect::Focus("designer3".into())]);
            a.common.focus = Some("designer3".into());
            assert_eq!(a.key(key(up)), [Effect::Focus("chief".into())]);
            a.common.focus = Some("chief".into());
            a.key(key(KeyCode::Char('2')));
            assert_eq!(a.key(key(down)), [Effect::Focus("reviewer".into())]);
        }
    }

    #[test]
    fn up_and_down_recall_earlier_lines_and_tab_completes() {
        let mut a = app(Kind::Agents);
        a.commands = vec!["send".into(), "status".into(), "history".into()];
        for line in ["status", "history chief"] {
            typed(&mut a, line);
            a.ran = None; // ended
        }
        a.key(key(KeyCode::Char(':')));
        a.key(key(KeyCode::Up));
        assert_eq!(a.common.mode, Mode::Command("history chief".into()));
        a.key(key(KeyCode::Up));
        assert_eq!(a.common.mode, Mode::Command("status".into()));
        a.key(key(KeyCode::Up));
        assert_eq!(
            a.common.mode,
            Mode::Command("status".into()),
            "stops at the oldest"
        );
        a.key(key(KeyCode::Down));
        a.key(key(KeyCode::Down));
        assert_eq!(
            a.common.mode,
            Mode::Command(String::new()),
            "past the newest: empty"
        );
        for c in "hi".chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.key(key(KeyCode::Tab));
        a.key(key(KeyCode::Char('r')));
        a.key(key(KeyCode::Char('e')));
        a.key(key(KeyCode::Tab));
        assert_eq!(a.common.mode, Mode::Command("history reviewer ".into()));
    }

    #[test]
    fn the_skills_picker_key_is_normal_mode_only_in_agents_and_profile() {
        let a_key = key(KeyCode::Char('a'));
        let held = |modifiers| KeyEvent::new(KeyCode::Char('a'), modifiers);
        let name: SeatName = "chief".parse().unwrap();
        for kind in [Kind::Agents, Kind::Profile] {
            let mut a = app(kind);
            // Held with Ctrl or Alt it is another key.
            for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
                assert!(a.key(held(modifiers)).is_empty());
                assert_eq!(a.common.mode, Mode::Normal);
            }
            assert_eq!(a.key(a_key), [Effect::ChooseSkills(name.clone())]);
            assert_eq!(a.common.mode, Mode::Choosing);
            // A 33-column sidebar leaves the footer 31: the popup's own words for the two keys fit it.
            assert_eq!(text(&a.footer(31).0), "CHOOSE  Space tick · Enter save");
            // One picker at a time: the popup has the keys, and one that reaches the part does nothing.
            for code in [
                KeyCode::Char('a'),
                KeyCode::Char('e'),
                KeyCode::Enter,
                KeyCode::Esc,
            ] {
                assert!(a.key(key(code)).is_empty(), "{code:?}");
                assert_eq!(a.common.mode, Mode::Choosing, "{code:?}");
            }
            // Its result ends it: the words when something was saved, nothing when nothing changed.
            let saved = "saved for next start: chief +sql-migrations";
            a.update(Update::SeatChosen(Ok(Some(saved.into()))));
            assert_eq!(a.common.mode, Mode::Normal);
            assert_eq!(a.common.said, Some(Ok(saved.into())));
            a.common.said = None;
            assert_eq!(a.key(a_key), [Effect::ChooseSkills(name.clone())]);
            a.update(Update::SeatChosen(Ok(None)));
            assert_eq!(
                (a.common.mode.clone(), a.common.said.clone()),
                (Mode::Normal, None)
            );
            assert_eq!(a.key(a_key), [Effect::ChooseSkills(name.clone())]);
            a.update(Update::SeatChosen(Err("no seat for chief".into())));
            assert_eq!(text(&a.footer(33).0), "NORMAL  no seat for chief");
            // The words `e` uses when there is nothing to open it for or on.
            a.common.in_tmux = false;
            assert!(a.key(a_key).is_empty());
            assert_eq!(a.common.said, Some(Err("the picker needs tmux".into())));
            a.common.in_tmux = true;
            a.common.focus = None;
            assert!(a.key(a_key).is_empty());
            assert_eq!(a.common.said, Some(Err("no agent selected".into())));
            assert_eq!(a.common.mode, Mode::Normal);
            a.key(key(KeyCode::Char(':')));
            assert!(a.key(a_key).is_empty());
            assert_eq!(a.common.mode, Mode::Command("a".into()));
        }
        // In the talk and trace parts the key is not the picker's.
        for kind in [Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            assert!(a.key(a_key).is_empty(), "{kind:?}");
            assert_eq!(a.common.mode, Mode::Normal, "{kind:?}");
        }
        for help in [agents::HELP, profile::HELP] {
            let row = ("a", "choose the selected agent's skills and MCP servers");
            assert!(help.contains(&row));
        }
        assert!(!talk::HELP
            .iter()
            .chain(trace::HELP)
            .any(|(keys, _)| *keys == "a"));
    }

    #[test]
    fn seat_edit_key_is_normal_mode_only_in_agents_and_profile() {
        let e = key(KeyCode::Char('e'));
        let name: SeatName = "chief".parse().unwrap();
        for kind in [Kind::Agents, Kind::Profile] {
            let mut a = app(kind);
            assert_eq!(a.key(e), [Effect::EditSeat(name.clone())]);
            assert!(a.key(e).is_empty());
            assert_eq!(a.common.said, Some(Err("seat edit already open".into())));
            a.update(Update::SeatEdited(name.clone(), Ok(Outcome::Saved)));
            assert_eq!(text(&a.footer(32).0), "NORMAL  saved for next start");
            assert_eq!(a.key(e), [Effect::EditSeat(name.clone())]);
            a.update(Update::SeatEdited(name.clone(), Ok(Outcome::Unchanged)));
            a.common.in_tmux = false;
            assert!(a.key(e).is_empty());
            assert_eq!(a.common.said, Some(Err("seat edit needs tmux".into())));
            a.key(key(KeyCode::Char(':')));
            assert!(a.key(e).is_empty());
            assert_eq!(a.common.mode, Mode::Command("e".into()));
        }
    }

    #[test]
    fn one_line_of_output_goes_to_the_footer_more_opens_the_overlay() {
        let mut a = app(Kind::Talk);
        let [Effect::Run(run, _)] = typed(&mut a, "status")[..] else {
            panic!("no run")
        };
        a.update(Update::Output(run, "◐ 1 working".into(), false));
        a.update(Update::Ran(run, Ok(())));
        assert_eq!(a.common.said, Some(Ok("◐ 1 working".into())));
        assert_eq!(a.ran, None);

        // A failure with nothing printed says how it ended, in red.
        let [Effect::Run(run, _)] = typed(&mut a, "nope")[..] else {
            panic!("no run")
        };
        a.update(Update::Ran(run, Err("exit 2".into())));
        assert_eq!(a.common.said, Some(Err(":nope: exit 2".into())));

        let [Effect::Run(run, _)] = typed(&mut a, "history %")[..] else {
            panic!("no run")
        };
        a.update(Update::Output(run, "one".into(), false));
        a.update(Update::Output(run, "two".into(), false));
        a.update(Update::Output(run + 7, "another run's".into(), false));
        a.tick(0);
        assert_eq!(a.common.mode, Mode::Output);
        let rows: Vec<String> = a.output_body(30).iter().map(text).collect();
        assert_eq!(rows, [":history %", "one", "two", "running… Esc stops"]);
        // Esc stops a running command and leaves its output open; then Esc closes it.
        assert_eq!(a.key(key(KeyCode::Esc)), [Effect::Stop]);
        a.update(Update::Ran(run, Err("stopped".into())));
        assert_eq!(a.common.mode, Mode::Output);
        assert!(a.key(key(KeyCode::Esc)).is_empty());
        assert_eq!((a.common.mode.clone(), a.ran.clone()), (Mode::Normal, None));
    }

    #[test]
    fn a_command_still_running_after_a_second_opens_and_q_stops_it() {
        let mut a = app(Kind::Agents);
        let [Effect::Run(run, _)] = typed(&mut a, "status --follow")[..] else {
            panic!("no run")
        };
        a.tick(5_000);
        assert_eq!(a.common.mode, Mode::Normal);
        a.tick(5_999);
        assert_eq!(a.common.mode, Mode::Normal);
        a.tick(6_000);
        assert_eq!(a.common.mode, Mode::Output);
        assert_eq!(a.key(key(KeyCode::Char('q'))), [Effect::Stop]);
        assert_eq!(a.common.mode, Mode::Normal);
        // Its late end changes nothing.
        a.update(Update::Ran(run, Err("stopped".into())));
        assert_eq!(a.common.said, None);
    }

    #[test]
    fn w_offers_the_panes_found_and_opens_the_chosen_one() {
        let mut a = app(Kind::Trace);
        assert_eq!(a.key(key(KeyCode::Char('w'))), [Effect::ListPanes]);
        a.pick(vec![]);
        assert!(matches!(&a.common.said, Some(Err(e)) if e.contains("atm-chat-NAME")));
        a.pick(vec!["diff".into(), "prs".into()]);
        a.key(key(KeyCode::Char('j')));
        a.key(key(KeyCode::Char('j')));
        let rows: Vec<String> = a.pick_body(30).iter().map(text).collect();
        assert_eq!(rows[1..], [" diff", " prs"]);
        assert_eq!(a.key(key(KeyCode::Enter)), [Effect::OpenPane("prs".into())]);
        assert_eq!(a.common.mode, Mode::Normal);
        for cancel in [KeyCode::Char('q'), KeyCode::Esc] {
            a.pick(vec!["diff".into()]);
            assert!(a.key(key(cancel)).is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
        }
        let mut a = App::new(Kind::Talk, None, false);
        assert!(a.key(key(KeyCode::Char('w'))).is_empty(), "needs tmux");
    }

    fn name_popup(a: &mut App, keychar: char, title: &str) -> u64 {
        let effects = a.key(key(KeyCode::Char(keychar)));
        let [Effect::NamePopup(request, shown)] = effects.as_slice() else {
            panic!("expected name popup: {effects:?}");
        };
        assert_eq!(shown, title);
        assert!(text(&a.footer(72).0).contains("naming…"));
        *request
    }

    fn no_popup(a: &mut App, request: u64) {
        assert!(a
            .update(Update::SeatNamed(request, Err("no client".into())))
            .is_empty());
        assert_eq!(a.common.said, None);
    }

    #[test]
    fn o_and_shift_o_ask_for_a_name_in_every_part() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace, Kind::Profile] {
            let mut a = app(kind);
            a.common.agents[1].lead = Some("chief".into());
            a.common
                .section_names
                .insert("chief".into(), "design".into());
            // The lead itself and an ordinary member both place the new agent under the lead.
            for (id, c, prompt, lead) in [
                ("chief", 'o', "new agent in design", Some("chief")),
                ("designer3", 'o', "new agent in design", Some("chief")),
                ("designer3", 'O', "new section", None),
                ("reviewer", 'o', "new agent", None),
            ] {
                a.common.focus = Some(id.into());
                let request = name_popup(&mut a, c, prompt);
                no_popup(&mut a, request);
                assert!(text(&a.footer(72).0).starts_with(&format!("{prompt}: ")));
                a.paste("new agent");
                assert!(a.key(key(KeyCode::Enter)).is_empty());
                assert!(text(&a.footer(31).0).ends_with("use A–Z, a–z, 0–9, ._-"));
                a.key(key(KeyCode::Esc));
                assert_eq!(a.common.mode, Mode::Normal);
                let request = name_popup(&mut a, c, prompt);
                no_popup(&mut a, request);
                a.paste("new-agent");
                let effects = a.key(key(KeyCode::Enter));
                let [Effect::LoadSeat(_, name, source)] = effects.as_slice() else {
                    panic!("expected defaults lookup: {effects:?}");
                };
                assert_eq!(name.as_str(), "new-agent");
                assert_eq!(source.selected.id, id);
                assert_eq!(source.section.as_ref().map(|(head, _)| head.as_str()), lead);
                assert_eq!(source.new_section, c == 'O');
                assert!(a.key(key(KeyCode::Esc)).is_empty());
            }
            let request = name_popup(&mut a, 'O', "new section");
            no_popup(&mut a, request);
            assert!(a.key(key(KeyCode::Enter)).is_empty(), "empty cancels");
            assert_eq!(a.common.mode, Mode::Normal);
        }
    }

    #[test]
    fn popup_accepts_on_the_original_source_and_ignores_late_results() {
        let mut a = app(Kind::Agents);
        a.common.focus = Some("reviewer".into());
        let old = name_popup(&mut a, 'o', "new agent");
        assert!(a.update(Update::SeatNamed(old, Ok(None))).is_empty());
        assert_eq!(a.common.mode, Mode::Normal, "popup cancelled");

        let request = name_popup(&mut a, 'O', "new section");
        a.common.focus = Some("chief".into());
        let name: SeatName = "new-agent".parse().unwrap();
        assert!(a
            .update(Update::SeatNamed(old, Ok(Some(name.clone()))))
            .is_empty());
        let effects = a.update(Update::SeatNamed(request, Ok(Some(name.clone()))));
        let [Effect::LoadSeat(load, accepted, source)] = effects.as_slice() else {
            panic!("expected defaults lookup: {effects:?}");
        };
        assert_eq!(*accepted, name);
        assert_eq!(source.selected.id, "reviewer");
        assert!(source.new_section);
        assert_eq!(a.common.mode, Mode::LoadSeat(*load));
        assert!(a
            .update(Update::SeatNamed(request, Err("late".into())))
            .is_empty());
        assert_eq!(a.common.mode, Mode::LoadSeat(*load));
    }

    #[test]
    fn refused_seat_name_hints_fit_a_33_column_pane() {
        let mut a = app(Kind::Agents);
        for (name, hint) in [
            ("_agent".to_owned(), "start with A–Z/a–z/0–9"),
            ("a".repeat(65), "at most 64 characters"),
        ] {
            let request = name_popup(&mut a, 'O', "new section");
            no_popup(&mut a, request);
            a.paste(&name);
            assert!(a.key(key(KeyCode::Enter)).is_empty());
            let (footer, cursor) = a.footer(31); // one margin cell on each side
            let shown = text(&footer);
            assert!(shown.ends_with(hint), "{shown:?}");
            assert!(width(&shown) <= 31 && cursor.is_some_and(|col| col > 0));
            assert!(matches!(&a.common.mode, Mode::NameSeat { text, .. } if text == &name));
            a.key(key(KeyCode::Esc));
        }
    }

    #[test]
    fn only_enter_or_edit_confirms_creation_and_success_waits_for_status() {
        let proposal = Box::new(Proposal {
            name: "new-agent".parse().unwrap(),
            config: Default::default(),
            responsibilities: String::new(),
            section_title: None,
            start_dir: "/work".into(),
        });
        let mut a = app(Kind::Trace);
        a.common.mode = Mode::LoadSeat(2);
        a.update(Update::SeatDefaults(1, Ok(proposal.clone())));
        assert_eq!(a.common.mode, Mode::LoadSeat(2), "cancelled read ignored");
        a.update(Update::SeatDefaults(2, Ok(proposal.clone())));
        assert!(
            a.key(key(KeyCode::Char('w'))).is_empty(),
            "confirmation consumes other keys"
        );
        assert_eq!(a.common.mode, Mode::Normal);
        for (c, edit) in [(KeyCode::Enter, false), (KeyCode::Char('e'), true)] {
            a.common.mode = Mode::ConfirmSeat(proposal.clone());
            assert_eq!(a.key(key(c)), [Effect::CreateSeat(proposal.clone(), edit)]);
            assert!(a.key(key(KeyCode::Char('C'))).is_empty());
            assert!(a.paste("ignored in named creation").is_empty());
            assert_eq!(a.common.mode, Mode::CreatingSeat(None));
            assert!(a.key(key(KeyCode::Enter)).is_empty(), "submit only once");
            a.update(Update::SeatCreated(Ok(None)));
            assert_eq!(a.common.mode, Mode::Normal);
            assert!(
                a.tick(0).is_empty(),
                "editor cancellation leaves focus alone"
            );
        }
        a.common.mode = Mode::CreatingSeat(None);
        a.update(Update::SeatCreated(Ok(Some(proposal.name.clone()))));
        assert!(
            a.tick(0).is_empty(),
            "do not select a name missing from live status"
        );
        a.common.agents.push(status("new-agent", Work::Idle));
        assert_eq!(a.tick(0), [Effect::BriefNewSeat(proposal.name.clone())]);
        assert!(a.tick(0).is_empty());
    }

    #[test]
    fn only_following_talk_starts_a_quick_chat() {
        for (kind, pin) in [
            (Kind::Agents, None),
            (Kind::Trace, None),
            (Kind::Profile, None),
            (Kind::Talk, Some("chief".into())),
        ] {
            let mut a = App::new(kind, pin, true);
            assert_eq!(a.key(key(KeyCode::Char('C'))), [Effect::GoQuickTalk]);
            assert_eq!(a.common.mode, Mode::Normal);
        }
        for in_tmux in [false, true] {
            let mut a = App::new(Kind::Talk, None, in_tmux);
            assert_eq!(a.key(key(KeyCode::Char('C'))), [Effect::CreateQuickSeat]);
            assert_eq!(a.common.mode, Mode::CreatingSeat(Some(String::new())));
        }
    }

    #[test]
    fn quick_chat_keeps_only_plain_text_backspace_and_paste() {
        let name: SeatName = "quick-1".parse().unwrap();
        for finishing in [false, true] {
            let mut a = app(Kind::Talk);
            a.common.mode = if finishing {
                Mode::FinishingSeat(name.clone(), Some(String::new()))
            } else {
                Mode::CreatingSeat(Some(String::new()))
            };
            assert!(a.key(key(KeyCode::Backspace)).is_empty()); // Empty is a no-op.
            assert!(a
                .key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT))
                .is_empty());
            assert!(a.key(key(KeyCode::Char('界'))).is_empty());
            assert!(a.key(key(KeyCode::Backspace)).is_empty());
            assert!(a.paste("a\nb").is_empty());
            for ignored in [
                key(KeyCode::Enter),
                key(KeyCode::Left),
                key(KeyCode::Tab),
                key(KeyCode::F(1)),
                alt(KeyCode::Char('w')),
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
            ] {
                assert!(a.key(ignored).is_empty(), "{ignored:?}");
            }
            let kept = Some("Ca\nb".into());
            let want = if finishing {
                Mode::FinishingSeat(name.clone(), kept)
            } else {
                Mode::CreatingSeat(kept)
            };
            assert_eq!(a.common.mode, want);
        }
    }

    #[test]
    fn quick_chat_esc_only_leaves_after_creation_is_accepted() {
        let mut a = app(Kind::Talk);
        let name: SeatName = "quick-1".parse().unwrap();
        a.common.mode = Mode::CreatingSeat(Some("kept".into()));
        assert!(a.key(key(KeyCode::Esc)).is_empty());
        assert_eq!(a.common.mode, Mode::CreatingSeat(Some("kept".into())));
        a.update(Update::SeatCreated(Ok(Some(name.clone()))));
        assert_eq!(
            a.common.mode,
            Mode::FinishingSeat(name, Some("kept".into()))
        );
        assert!(a.key(key(KeyCode::Esc)).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        a.common.agents.push(status("quick-1", Work::Idle));
        assert_eq!(a.take_ready_quick(), None);
        assert!(a.tick(0).is_empty());
    }

    #[test]
    fn quick_chat_footer_keeps_the_tail_and_reserves_its_cursor() {
        let mut a = app(Kind::Talk);
        let name: SeatName = "quick-1".parse().unwrap();
        for (mode, hint) in [
            (
                Mode::CreatingSeat(Some(String::new())),
                "creating and starting…",
            ),
            (
                Mode::FinishingSeat(name.clone(), Some(String::new())),
                "waiting for agent · Esc closes",
            ),
        ] {
            a.common.mode = mode;
            assert_eq!(text(&a.footer(40).0), format!("CREATE  {hint}"));
        }
        for mode in [
            Mode::CreatingSeat(Some("wide界 before\nafter".into())),
            Mode::FinishingSeat(name, Some("wide界 before\nafter".into())),
        ] {
            a.common.mode = mode;
            let (line, cursor) = a.footer(16);
            assert_eq!(text(&line), "CREATE  e after");
            assert_eq!(cursor, Some(15));
        }
    }

    #[test]
    fn quick_chat_waits_for_its_own_status_then_opens_its_draft() {
        let name: SeatName = "quick-1".parse().unwrap();
        for draft in ["first\nsecond", ""] {
            let mut a = app(Kind::Talk);
            a.common.mode = Mode::FinishingSeat(name.clone(), Some(draft.into()));
            assert_eq!(a.take_ready_quick(), None);
            a.common.agents.push(status("quick-1", Work::Idle));
            let (ready, kept) = a.take_ready_quick().unwrap();
            assert_eq!((&ready, kept.as_str()), (&name, draft));
            assert_eq!(a.take_ready_quick(), None);
            a.common.focus = Some(ready.to_string());
            a.brief_quick(&ready, &kept);
            assert_eq!(a.common.mode, Mode::Insert);
            assert_eq!(a.common.agent(), Some("quick-1"));
            if !draft.is_empty() {
                assert!(
                    matches!(a.send(false).as_slice(), [Effect::Send(to, params)] if to == "quick-1" && params.body == draft)
                );
            }
        }
    }

    #[test]
    fn quick_chat_never_types_into_a_different_agents_draft() {
        let name: SeatName = "quick-1".parse().unwrap();
        let mut a = app(Kind::Talk);
        a.write();
        a.paste("chief's draft");
        a.leave();
        a.common.pinned = Some("chief".into());
        a.common.focus = Some(name.to_string());
        a.brief_quick(&name, "only for the new agent");
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(a.common.said, Some(Ok("started quick-1".into())));
        a.write();
        assert!(
            matches!(a.send(false).as_slice(), [Effect::Send(to, params)] if to == "chief" && params.body == "chief's draft")
        );
    }

    #[test]
    fn quick_request_closes_modes_that_can_leave_and_preserves_the_draft() {
        let proposal = Box::new(Proposal {
            name: "another".parse().unwrap(),
            config: Default::default(),
            responsibilities: String::new(),
            section_title: None,
            start_dir: ".".into(),
        });
        let mut a = app(Kind::Talk);
        a.write();
        a.paste("old draft");
        for mode in [
            Mode::Normal,
            Mode::Insert,
            Mode::Help,
            Mode::Usage,
            Mode::Jump("chi".into()),
            Mode::Command("status".into()),
            Mode::RenameSection {
                head: "chief".into(),
                text: "title".into(),
            },
            Mode::NameSeat {
                source: Box::new(Source {
                    selected: status("chief", Work::Idle),
                    section: None,
                    new_section: false,
                }),
                text: "another".into(),
                invalid: false,
            },
            Mode::LoadSeat(1),
            Mode::ConfirmSeat(proposal),
            Mode::ConfirmStop(vec!["chief".into()]),
            Mode::Pick(vec!["diff".into()], 0),
            Mode::Output,
        ] {
            a.common.mode = mode.clone();
            a.ran = (mode == Mode::Output).then(|| Ran {
                run: 1,
                line: "status".into(),
                output: Vec::new(),
                ended: Some(Ok(())),
                started: None,
                scroll: 0,
            });
            assert_eq!(
                a.talk_request(TalkRequest::Quick),
                [Effect::CreateQuickSeat],
                "{mode:?}"
            );
            assert_eq!(
                a.common.mode,
                Mode::CreatingSeat(Some(String::new())),
                "{mode:?}"
            );
            assert!(a.ran.is_none(), "finished output closes as with Esc");
        }
        a.write();
        assert!(
            matches!(a.send(false).as_slice(), [Effect::Send(to, params)] if to == "chief" && params.body == "old draft")
        );
    }

    #[test]
    fn quick_request_does_not_stop_or_restart_busy_modes() {
        let mut a = app(Kind::Talk);
        let source = Box::new(Source {
            selected: status("chief", Work::Idle),
            section: None,
            new_section: false,
        });
        for mode in [
            Mode::Output,
            Mode::Choosing,
            Mode::NamingSeat(1, source),
            Mode::Dictate {
                id: 7,
                recording: None,
            },
            Mode::Dictate {
                id: 8,
                recording: Some(Recording {
                    since: 0,
                    held: false,
                }),
            },
            Mode::CreatingSeat(None),
            Mode::CreatingSeat(Some("mine".into())),
            Mode::FinishingSeat("quick-1".parse().unwrap(), Some("mine".into())),
        ] {
            a.common.mode = mode.clone();
            a.ran = (mode == Mode::Output).then(|| Ran {
                run: 1,
                line: "status".into(),
                output: Vec::new(),
                ended: None,
                started: None,
                scroll: 0,
            });
            assert!(a.talk_request(TalkRequest::Quick).is_empty(), "{mode:?}");
            assert_eq!(a.common.mode, mode);
        }
    }

    #[test]
    fn an_insert_request_cannot_take_over_a_creating_part_after_a_click() {
        let mut a = app(Kind::Talk);
        assert!(a.talk_request(TalkRequest::Insert).is_empty());
        assert_eq!(
            a.common.mode,
            Mode::Insert,
            "ordinary requests still open the box"
        );
        for mode in [
            Mode::CreatingSeat(Some("mine".into())),
            Mode::FinishingSeat("quick-1".parse().unwrap(), Some("mine".into())),
        ] {
            a.common.mode = mode.clone();
            a.common.focus = Some("reviewer".into());
            assert!(a.talk_request(TalkRequest::Insert).is_empty());
            assert_eq!(a.common.mode, mode);
            assert_eq!(a.common.agent(), Some("reviewer"));
        }
    }

    #[test]
    fn quick_chat_uses_the_same_standalone_rules_as_o() {
        for (kind, pin, reason) in [
            (Kind::Agents, None, "creation needs a Talk pane"),
            (Kind::Trace, None, "creation needs a Talk pane"),
            (Kind::Profile, None, "creation needs a Talk pane"),
            (
                Kind::Talk,
                Some("chief".into()),
                "run Talk without an id to create an agent",
            ),
        ] {
            let mut a = App::new(kind, pin, false);
            assert!(a.key(key(KeyCode::Char('C'))).is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
            assert_eq!(a.common.said, Some(Err(reason.into())));
        }
        let mut a = App::new(Kind::Talk, None, false);
        assert_eq!(a.key(key(KeyCode::Char('C'))), [Effect::CreateQuickSeat]);
        a.paste("drop on refusal");
        a.update(Update::SeatCreated(Err("seat refused".into())));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(text(&a.footer(31).0), "NORMAL  seat refused");
        assert_eq!(a.key(key(KeyCode::Char('C'))), [Effect::CreateQuickSeat]);
        assert_eq!(a.common.mode, Mode::CreatingSeat(Some(String::new())));
    }

    #[test]
    fn only_a_following_talk_part_can_create_outside_tmux() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace, Kind::Profile] {
            let mut a = app(kind);
            a.common.in_tmux = false;
            for c in ['o', 'O'] {
                assert!(a.key(key(KeyCode::Char(c))).is_empty());
                if kind == Kind::Talk {
                    assert!(matches!(a.common.mode, Mode::NameSeat { .. }));
                    a.key(key(KeyCode::Esc));
                } else {
                    assert_eq!(a.common.mode, Mode::Normal);
                    assert_eq!(
                        a.common.said,
                        Some(Err("creation needs a Talk pane".into()))
                    );
                }
            }
        }
    }

    #[test]
    fn of_atm_chat_only_focus_runs_from_the_colon_line() {
        let mut a = app(Kind::Talk);
        assert_eq!(
            typed(&mut a, "chat focus pi-1"),
            [Effect::Run(
                1,
                vec!["chat".into(), "focus".into(), "pi-1".into()]
            )]
        );
        a.ran = None;
        assert!(typed(&mut a, "chat diff").is_empty());
    }

    #[test]
    fn a_number_repeats_a_moving_key_in_the_output_and_in_the_list_of_panes() {
        let press = |a: &mut App, keys: &str| {
            for c in keys.chars() {
                a.key(key(KeyCode::Char(c)));
            }
        };
        let mut a = app(Kind::Agents);
        a.pick(["a", "b", "c", "d"].map(String::from).to_vec());
        let at = |a: &App| match &a.common.mode {
            Mode::Pick(_, at) => *at,
            other => panic!("{other:?}"),
        };
        press(&mut a, "2j");
        assert_eq!(at(&a), 2);
        press(&mut a, "9j");
        assert_eq!(at(&a), 3);
        press(&mut a, "3k");
        assert_eq!(at(&a), 0);
        a.key(key(KeyCode::Esc));

        let [Effect::Run(run, _)] = a.command_line(Some("history %".into()))[..] else {
            panic!("no run")
        };
        for line in ["one", "two", "three", "four"] {
            a.update(Update::Output(run, line.into(), false));
        }
        a.tick(0);
        assert_eq!(a.common.mode, Mode::Output);
        press(&mut a, "3k");
        assert_eq!(a.ran.as_ref().map(|r| r.scroll), Some(3));
        press(&mut a, "2j");
        assert_eq!(a.ran.as_ref().map(|r| r.scroll), Some(1));
        // Half pages too: two of them, of ten rows each.
        a.common.height = 20;
        a.count = Some(2);
        a.half_up();
        assert_eq!(a.ran.as_ref().map(|r| r.scroll), Some(21));
    }

    /// Done-when 23: every action in goal 30 runs by its name, with no key event.
    #[test]
    fn every_action_is_called_by_its_name() {
        use atm_core::step::{Step, StepKind};
        use atm_protocol::{TraceLine, TurnStart};

        // About an agent.
        let mut a = app(Kind::Talk);
        assert_eq!(a.agent_next(), [Effect::Focus("designer3".into())]);
        assert_eq!(a.agent_prev(), [Effect::Focus("reviewer".into())]);
        assert!(a.agent_jump(None).is_empty());
        assert_eq!(a.common.mode, Mode::Jump(String::new()));
        assert_eq!(
            a.agent_jump(Some("rev")),
            [Effect::Focus("reviewer".into())]
        );
        assert_eq!(a.common.mode, Mode::Normal);
        assert!(a.search_conversation(None).is_empty());
        assert_eq!(a.common.mode, Mode::Search(String::new()));
        assert!(a.search_conversation(Some("hello".into())).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert!(a.searching());
        assert!(a.search_next(false).is_empty());
        assert!(a.search_next(true).is_empty());
        assert!(a.dismiss().is_empty());
        assert!(!a.searching());
        assert_eq!(a.interrupt(), [Effect::Interrupt("chief".into())]);
        assert!(a.write().is_empty());
        assert_eq!(a.common.mode, Mode::Insert);
        a.paste("first");
        let [Effect::Send(_, p)] = &a.send(true)[..] else {
            panic!("no send")
        };
        assert_eq!((p.body.as_str(), p.blocker), ("first", true));
        a.update(Update::Sent("chief".into(), Ok("m1 sent to chief".into())));
        a.paste("second");
        let [Effect::Send(_, p)] = &a.send_held()[..] else {
            panic!("no send")
        };
        assert_eq!((p.body.as_str(), p.blocker), ("second", false));
        assert_eq!(app(Kind::Agents).write(), [Effect::GoTalk { insert: true }]);

        // About the window.
        assert_eq!(a.trace_toggle(), [Effect::ToggleTrace]);
        assert_eq!(a.talk_second(), [Effect::SecondTalk("chief".into())]);
        assert_eq!(a.layout_default(), [Effect::DefaultLayout]);
        assert_eq!(a.open_pane(None), [Effect::ListPanes]);
        assert_eq!(
            a.open_pane(Some("diff".into())),
            [Effect::OpenPane("diff".into())]
        );
        assert_eq!(a.go_talk(), [Effect::GoTalk { insert: false }]);

        // A part's own screen: the list moves the selection.
        let mut list = app(Kind::Agents);
        assert_eq!(list.down(), [Effect::Focus("designer3".into())]);
        assert_eq!(list.bottom(), [Effect::Focus("reviewer".into())]);
        assert_eq!(list.top(), [Effect::Focus("chief".into())]);
        assert_eq!(list.up(), [Effect::Focus("chief".into())]);
        assert_eq!(list.half_down(), [Effect::Focus("reviewer".into())]);
        assert_eq!(list.half_up(), [Effect::Focus("chief".into())]);

        // The trace opens its tool result.
        let mut t = app(Kind::Trace);
        if let Part::Trace(tr) = &mut t.part {
            tr.trace = vec![
                TraceLine::Turn(TurnStart {
                    turn: 1,
                    at: 0,
                    message: None,
                    from: None,
                    schedule: None,
                }),
                TraceLine::Step(Step {
                    n: 2,
                    turn: 1,
                    kind: StepKind::ToolResult {
                        call: None,
                        ok: true,
                        size: 9,
                    },
                }),
            ];
        }
        assert_eq!(
            t.open(),
            [Effect::Body("chief".into(), 2, Shown::default())]
        );

        // The `:` line, its output, and stopping it.
        let mut c = app(Kind::Agents);
        assert!(c.command_line(None).is_empty());
        assert_eq!(c.common.mode, Mode::Command(String::new()));
        let [Effect::Run(run, _)] = c.command_line(Some("history %".into()))[..] else {
            panic!("no run")
        };
        for line in ["one", "two", "three"] {
            c.update(Update::Output(run, line.into(), false));
        }
        c.tick(0);
        assert_eq!(c.common.mode, Mode::Output);
        c.up();
        assert_eq!(c.ran.as_ref().map(|r| r.scroll), Some(1));
        c.bottom();
        assert_eq!(c.ran.as_ref().map(|r| r.scroll), Some(0));
        assert_eq!(c.command_stop(), [Effect::Stop]);
        assert_eq!(c.common.mode, Mode::Output, "stopping leaves it open");
        c.update(Update::Ran(run, Err("stopped".into())));
        assert!(c.command_stop().is_empty());
        assert_eq!((c.common.mode.clone(), c.ran.clone()), (Mode::Normal, None));

        // The picker moves with up and down too.
        c.pick(vec!["diff".into(), "prs".into()]);
        c.down();
        assert_eq!(
            c.common.mode,
            Mode::Pick(vec!["diff".into(), "prs".into()], 1)
        );
        c.up();
        assert_eq!(
            c.common.mode,
            Mode::Pick(vec!["diff".into(), "prs".into()], 0)
        );

        // Help, dismiss, leave, quit.
        assert!(c.leave().is_empty());
        assert!(c.help().is_empty());
        assert_eq!(c.common.mode, Mode::Help);
        assert!(c.leave().is_empty());
        assert_eq!(c.common.mode, Mode::Normal);
        c.common.said = Some(Ok("x".into()));
        assert!(c.dismiss().is_empty());
        assert_eq!(c.common.said, None);
        assert_eq!(c.quit(), [Effect::Quit]);
    }

    #[test]
    fn what_an_action_said_goes_at_the_next_key_or_agent() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            a.common.mode = Mode::Normal;
            a.common.said = Some(Ok(
                "interrupted reviewer; your next message goes first".into()
            ));
            a.key(key(KeyCode::Char('j')));
            assert_eq!(a.common.said, None, "{kind:?}");
            a.common.said = Some(Ok("x".into()));
            a.switched();
            assert_eq!(a.common.said, None, "{kind:?}");
        }
        // What the start said is about no agent: it is still there once the first agent is shown.
        let mut a = app(Kind::Talk);
        let why = "config.toml: [chat] panes: no atm-chat-files on PATH";
        a.say_at_start(why.into());
        assert_eq!(a.common.said, Some(Err(why.into())));
        a.switched();
        assert_eq!(a.common.said, Some(Err(why.into())));
        assert!(text(&a.footer(80).0).ends_with(why));
        a.switched();
        assert_eq!(a.common.said, None, "once");
        // What a layout left for a part to say, because the keyboard came to it: before its first agent is
        // shown it is said as at the start, and outlasts that agent's arrival.
        let mut a = App::new(Kind::Agents, None, true);
        a.told(why.into());
        assert_eq!(a.common.said, Some(Err(why.into())));
        a.common.focus = Some("chief".into());
        a.switched();
        assert_eq!(a.common.said, Some(Err(why.into())));
        assert!(text(&a.footer(80).0).ends_with(why));
        a.switched();
        assert_eq!(a.common.said, None, "once");
        // With an agent shown it goes like anything else said: at the next key or agent, and not again.
        for kind in [Kind::Agents, Kind::Talk] {
            let mut a = app(kind);
            a.common.mode = Mode::Normal;
            a.told(why.into());
            assert_eq!(a.common.said, Some(Err(why.into())), "{kind:?}");
            a.switched();
            assert_eq!(a.common.said, None, "{kind:?}");
            a.told(why.into());
            a.key(key(KeyCode::Char('j')));
            a.switched();
            assert_eq!(a.common.said, None, "{kind:?}");
        }
        // A key that says something says it.
        let mut t = app(Kind::Trace);
        t.common.mode = Mode::Normal;
        t.key(key(KeyCode::Enter));
        assert!(t.common.said.is_some());
    }
}
