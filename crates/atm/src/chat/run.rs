//! Runs one part in its terminal: draws it, reads keys, follows the daemon's streams for the agent it shows, polls
//! tmux for the window's focus, and carries out what the part asks.

use super::agents;
use super::app::{draw, App, Effect, Kind, Part};
use super::command::{self, Running};
use super::copy;
use super::feed::{self, Feed, Stream, Update};
use super::links::Marks;
use super::panes::{self, programs};
use super::text::now_ms;
use super::tmux::{classify, marked, open_for, Launch, Pane, TalkRequest, Tmux};
use super::{choices, name_popup, picker, picture, scratch, seat_create, seat_edit, voice};
use atm_core::paths::Paths;
use atm_protocol::{Interrupted, MeResult, SeenResult, Sent, StatusLine, StepBody, StepBodyParams};
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
    Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// How often a part asks tmux for the window's focus.
const POLL: Duration = Duration::from_millis(300);
/// How long the loop waits for a key before drawing again.
const FRAME: Duration = Duration::from_millis(100);
/// Asks the terminal for the mouse: presses and releases, moves while a button is down, in the form that has no
/// limit on columns. Not every move of the pointer, which crossterm's own switch would ask for.
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
/// Profile's height in a roomy column, including title and footer.
const PROFILE_ROWS: u16 = 20;

/// Refuses an agent: `atm chat` is for people. Also says plainly when the daemon is not there.
pub fn person_only(socket: &Path) -> Result<(), String> {
    let me: MeResult =
        crate::client::call(socket, "me", serde_json::json!({}), Duration::from_secs(10))
            .map_err(|e| e.to_string())
            .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))?;
    match me {
        MeResult::Person { .. } => Ok(()),
        _ => Err("atm chat is for people; agents use atm send and atm history".into()),
    }
}

/// `atm chat` alone runs talk in the caller's pane, with the other parts beside it.
/// tmux's `focus-events` is server-wide, so leave it to the user's configuration.
pub fn layout(paths: &Paths, commands: Vec<String>) -> Result<(), String> {
    let tmux = Tmux::here().ok_or(
        "atm chat needs tmux: it opens its parts in the current window. Outside tmux, run one part:\n  \
         atm chat agents\n  atm chat profile\n  atm chat talk [ID]\n  atm chat trace [ID]",
    )?;
    let show_layout = |launch: &Launch| {
        let status = crate::client::call(
            &paths.socket(),
            "status",
            serde_json::json!({}),
            Duration::from_secs(2),
        )
        .ok()
        .and_then(|value| serde_json::from_value::<StatusLine>(value).ok());
        let list_rows = status.map_or(12, |s| agents::rows_needed(&agents::arrange(s.agents)));
        let (agents, notice) = default_layout(&tmux, launch, list_rows, panes::named(paths))?;
        tmux.select(&agents)?;
        // The keyboard is in the agents part now, so that part says what could not be done. It is narrow and
        // cuts the reason short, so the talk part says it too, whole.
        if let Some(why) = &notice {
            let _ = tmux.notify(&agents, why);
        }
        Ok(notice)
    };
    if tmux.panes()?.iter().any(|p| !p.part.is_empty()) {
        // The layout was put back. What it could not do is said in the window and here, and is no failure.
        if let Some(why) = show_layout(&launch(paths)?)? {
            // Telling the talk part is extra: a tmux that fails now takes nothing from the layout or from the
            // line printed here.
            if let Ok(panes) = tmux.panes() {
                if let Some(talk) = classify(&panes, &tmux.pane).talk {
                    let _ = tmux.notify(&talk, &why);
                }
            }
            eprintln!("atm: {why}");
        }
        return Ok(());
    }
    // The caller's pane is not ours to kill, even though we lay out new ones around it. It is the talk part.
    run_part(paths, Kind::Talk, None, commands, false, show_layout)
}

fn home() -> Result<Option<PathBuf>, String> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::absolute)
        .transpose()
        .map_err(|e| format!("cannot resolve HOME: {e}"))
}

/// This same `atm`, started with the same state and settings selection.
fn launch(paths: &Paths) -> Result<Launch, String> {
    let atm_core_home = std::env::var_os("ATM_CORE_HOME")
        .filter(|value| !value.is_empty())
        .map(|_| std::path::absolute(&paths.root))
        .transpose()
        .map_err(|e| format!("cannot resolve ATM_CORE_HOME: {e}"))?;
    Ok(Launch {
        exe: std::env::current_exe().map_err(|e| format!("cannot find this atm: {e}"))?,
        atm_core_home,
        home: home()?,
        xdg_config_home: std::env::var_os("XDG_CONFIG_HOME"),
        path: std::env::var_os("PATH"),
    })
}

/// Runs one part until it is quit.
/// `commands` are atm's subcommand names, for completing the `:` line.
pub fn part(
    paths: &Paths,
    kind: Kind,
    pinned: Option<String>,
    commands: Vec<String>,
) -> Result<(), String> {
    run_part(paths, kind, pinned, commands, false, |_| Ok(None))
}

/// Create first so that a refusal goes to stderr without taking over the terminal.
pub fn new_chat(paths: &Paths, commands: Vec<String>) -> Result<(), String> {
    let name = seat_create::quick(&paths.socket(), home()?.as_deref(), None)?;
    run_part(
        paths,
        Kind::Talk,
        Some(name.to_string()),
        commands,
        true,
        |_| Ok(None),
    )
}

fn run_part(
    paths: &Paths,
    kind: Kind,
    pinned: Option<String>,
    commands: Vec<String>,
    write_at_start: bool,
    setup: impl FnOnce(&Launch) -> Result<Option<String>, String>,
) -> Result<(), String> {
    if let Some(id) = &pinned {
        if !atm_core::registry::valid_id(id) {
            return Err(format!("atm chat takes an agent ID, not '{id}'; use atm history to read other conversations"));
        }
    }
    let socket = &paths.socket();
    let tmux = Tmux::here();
    let launch = launch(paths)?;
    let mut terminal = ratatui::try_init().map_err(|e| format!("cannot use this terminal: {e}"))?;
    // What the setup could not do, though the part starts.
    let notice = match (|| {
        if let Some(t) = &tmux {
            t.mark(kind.name(), pinned.as_deref())?;
        }
        setup(&launch)
    })() {
        Ok(notice) => notice,
        Err(why) => {
            let _ = ratatui::try_restore();
            if let Some(t) = &tmux {
                t.unmark();
            }
            return Err(why);
        }
    };
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange);
    // Agents takes clicks, Talk takes drags, and both scroll with the wheel, as does Profile.
    let mouse = matches!(kind, Kind::Agents | Kind::Talk | Kind::Profile);
    if mouse {
        let _ = execute!(std::io::stdout(), Print(MOUSE_ON));
        // A part that dies must not leave its pane sending mouse moves and focus reports to the shell. This
        // runs before the hook that gives the screen back, which `try_init` set.
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(
                std::io::stdout(),
                Print(MOUSE_OFF),
                DisableFocusChange,
                DisableBracketedPaste
            );
            earlier(info);
        }));
    }
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(kind, pinned, tmux.is_some());
    app.commands = commands;
    if let Some(why) = notice {
        app.say_at_start(why);
    }
    if let Part::Profile(profile) = &mut app.part {
        profile.home.clone_from(&launch.home);
    }
    let mut runner = Runner {
        input_fresh: false,
        draining_input: false,
        paths,
        socket: socket.to_path_buf(),
        launch,
        app,
        tmux,
        feeds: Vec::new(),
        shows: None,
        tx,
        running: None,
        voice: voice::Jobs::default(),
        cursor_bar: None,
        marks: Marks::default(),
    };
    if write_at_start {
        runner.follow();
        runner.app.write();
    }
    let outcome = runner.run(&mut terminal, &rx);
    runner.voice.clear();
    scratch::clear();
    if runner.cursor_bar.is_some() {
        let _ = execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape);
    }
    if mouse {
        let _ = execute!(std::io::stdout(), Print(MOUSE_OFF));
    }
    let _ = execute!(std::io::stdout(), DisableFocusChange, DisableBracketedPaste);
    let _ = ratatui::try_restore();
    if let Some(t) = &runner.tmux {
        t.unmark();
    }
    outcome
}

/// The first key or paste after a regular poll must check for a new request before dispatch.
fn needs_input_poll(input_fresh: bool, event: &Event) -> bool {
    !input_fresh
        && match event {
            Event::Key(key) => key.kind != KeyEventKind::Release,
            Event::Paste(_) => true,
            _ => false,
        }
}

fn discard_queued_input(draining_input: bool, event: &Event) -> bool {
    draining_input && matches!(event, Event::Key(_) | Event::Paste(_))
}

fn terminal_event(app: &mut App, event: Event) -> Vec<Effect> {
    match event {
        Event::FocusGained => app.common.terminal_focused = true,
        Event::FocusLost => app.common.terminal_focused = false,
        Event::Key(key) if key.kind != KeyEventKind::Release => return app.key(key),
        Event::Mouse(mouse) => return app.mouse(mouse),
        Event::Paste(text) => return app.paste(&text),
        _ => {}
    }
    Vec::new()
}

struct Runner<'a> {
    paths: &'a Paths,
    socket: PathBuf,
    launch: Launch,
    app: App,
    tmux: Option<Tmux>,
    /// Whether input already triggered a poll in this 300 ms interval.
    /// A key here, a switch away and back, and another key within the interval can still miss a request.
    input_fresh: bool,
    /// Drain keys and paste left on this pane after a handover until the terminal polls quiet.
    draining_input: bool,
    feeds: Vec<(Stream, Feed)>,
    /// The agent the part showed at the last pass.
    shows: Option<String>,
    tx: Sender<Update>,
    /// The `:` command started last.
    running: Option<Running>,
    voice: voice::Jobs,
    /// Latest cursor shape sent to the terminal, or None for its usual shape.
    cursor_bar: Option<bool>,
    /// The web links the terminal has been told of.
    marks: Marks,
}

impl Runner<'_> {
    fn run(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        rx: &Receiver<Update>,
    ) -> Result<(), String> {
        let mut polled: Option<Instant> = None;
        loop {
            let mut effects = Vec::new();
            if polled.is_none_or(|at| at.elapsed() >= POLL) {
                polled = Some(Instant::now());
                if self.poll() {
                    return Ok(());
                }
            }
            self.follow();
            while let Ok(update) = rx.try_recv() {
                if matches!(&update, Update::Dictated(..)) && self.app.dictating() {
                    // Another pane may have changed focus since the last regular poll. Do not open
                    // a box for that new focus just because we saw the result before seeing the switch.
                    polled = Some(Instant::now());
                    if self.poll() {
                        return Ok(());
                    }
                    self.follow();
                }
                effects.extend(self.app.update(update));
            }
            if let Some((name, text)) = self.app.take_ready_quick() {
                if let Err(why) = self.focus_new_seat(name.as_str()) {
                    self.app.common.say(format!(
                        "started {name}; cannot open its message box: {why}"
                    ));
                } else {
                    self.follow();
                    self.app.brief_quick(&name, &text);
                }
            }
            effects.extend(self.app.tick(now_ms()));
            let cursor_bar = self.app.cursor_bar();
            if cursor_bar != self.cursor_bar {
                let shape = match cursor_bar {
                    Some(true) => SetCursorStyle::SteadyBar,
                    Some(false) => SetCursorStyle::SteadyBlock,
                    None => SetCursorStyle::DefaultUserShape,
                };
                let _ = execute!(std::io::stdout(), shape);
                self.cursor_bar = cursor_bar;
            }
            let frame = terminal
                .draw(|frame| draw(&mut self.app, frame))
                .map_err(|e| format!("cannot draw: {e}"))?;
            if let Some(marks) = self.marks.after(frame.buffer, self.app.links()) {
                let mut out = std::io::stdout();
                let _ = out.write_all(&marks).and_then(|()| out.flush());
            }
            // Wake at the release deadline, and dispatch a stop the tick already requested without
            // another full frame's wait.
            let wait = if effects
                .iter()
                .any(|e| matches!(e, Effect::KeepDictation(_)))
            {
                Duration::ZERO
            } else {
                self.app
                    .held_space_left(now_ms())
                    .map_or(FRAME, |left| FRAME.min(Duration::from_millis(left)))
            };
            if event::poll(wait).map_err(|e| format!("cannot read keys: {e}"))? {
                let event = event::read().map_err(|e| format!("cannot read keys: {e}"))?;
                if !discard_queued_input(self.draining_input, &event) {
                    if needs_input_poll(self.input_fresh, &event) {
                        polled = Some(Instant::now());
                        if self.poll() {
                            return Ok(());
                        }
                        self.follow();
                        self.input_fresh = true;
                    }
                    effects.extend(terminal_event(&mut self.app, event));
                }
            } else {
                self.draining_input = false;
            }
            let mut stops = Vec::new();
            for effect in effects {
                if let Effect::StopAgent(id) = effect {
                    stops.push(id);
                    continue;
                }
                if effect == Effect::QuitChat {
                    if let Some(t) = &self.tmux {
                        if let Err(why) = t.quit_chat_peers() {
                            self.app.common.say(why);
                            continue;
                        }
                    }
                }
                if matches!(effect, Effect::Quit | Effect::QuitChat) {
                    if let Some(r) = &self.running {
                        r.stop();
                    }
                    return Ok(());
                }
                self.carry_out(effect);
            }
            if !stops.is_empty() {
                let count = stops.len();
                if let Err(why) = feed::stop_agents(self.socket.clone(), stops, self.tx.clone()) {
                    for _ in 0..count {
                        self.app.update(Update::AgentStopped(Err(format!(
                            "cannot start stop: {why}"
                        ))));
                    }
                }
            }
        }
    }

    /// Reads the window's focus, whether it is shown, and any request for the talk part. True when a layout
    /// action asked this part to end.
    fn poll(&mut self) -> bool {
        self.input_fresh = false;
        let Some(poll) = self.tmux.as_ref().and_then(Tmux::poll) else {
            return false;
        };
        if poll.quit {
            // A layout action closed this part, in a pane atm did not make.
            if let Some(r) = &self.running {
                r.stop();
            }
            return true;
        }
        if self.app.kind() != Kind::Agents || poll.focus.is_some() {
            self.app.common.focus = poll.focus;
        }
        self.app.common.shown = poll.shown;
        if let Some(why) = poll.notice {
            if let Some(t) = &self.tmux {
                let _ = t.clear_notice();
            }
            // First the agent this poll brought, if it did: the notice is not about the one before.
            self.follow();
            self.app.told(why);
        }
        if let Some(request) = poll.talk {
            if let Some(t) = &self.tmux {
                let _ = t.clear_talk_request();
            }
            self.follow();
            for effect in self.app.talk_request(request) {
                self.carry_out(effect);
            }
        }
        false
    }

    /// Keeps one feed open for each stream the part needs, and starts over when it shows another agent.
    fn follow(&mut self) {
        let shows = self.app.common.agent().map(str::to_owned);
        if shows != self.shows {
            self.shows = shows;
            self.app.switched();
        }
        if let Part::Profile(profile) = &mut self.app.part {
            if let Some((id, generation)) = profile.refresh(&self.app.common, Instant::now()) {
                feed::seat(self.socket.clone(), id, generation, self.tx.clone());
            }
        }
        let wanted = self.app.streams();
        self.feeds.retain(|(stream, _)| wanted.contains(stream));
        for stream in wanted {
            if !self.feeds.iter().any(|(s, _)| *s == stream) {
                let feed = Feed::start(self.socket.clone(), stream.clone(), self.tx.clone());
                self.feeds.push((stream, feed));
            }
        }
    }

    fn carry_out(&mut self, effect: Effect) {
        let tx = self.tx.clone();
        let socket = self.socket.clone();
        match effect {
            Effect::Quit | Effect::QuitChat | Effect::StopAgent(_) => {}
            Effect::ReadUsage => {
                let started = feed::try_call(socket, "usage", serde_json::Value::Null, tx, |r| {
                    Some(Update::Usage(r))
                });
                if let Err(e) = started {
                    self.app
                        .update(Update::Usage(Err(format!("cannot start usage read: {e}"))));
                }
            }
            Effect::RenameSection { head, text } => {
                if let Err(e) = feed::rename_section(socket, head, text, tx) {
                    self.app
                        .update(Update::Said(Err(format!("cannot start seat update: {e}"))));
                }
            }
            Effect::EditSeat(name) => {
                let started = self
                    .tmux
                    .clone()
                    .ok_or("seat edit needs tmux".to_owned())
                    .and_then(|t| {
                        seat_edit::start(
                            self.paths.clone(),
                            socket,
                            name.clone(),
                            t,
                            self.launch.clone(),
                            tx,
                        )
                        .map_err(|e| format!("cannot start seat edit: {e}"))
                    });
                if let Err(why) = started {
                    self.app.update(Update::SeatEdited(name, Err(why)));
                }
            }
            Effect::NamePopup(request, title) => {
                let started = self
                    .tmux
                    .clone()
                    .ok_or_else(|| "naming needs tmux".into())
                    .and_then(|t| {
                        name_popup::start(t, self.launch.clone(), request, title, tx)
                            .map_err(|e| e.to_string())
                    });
                if let Err(why) = started {
                    self.app.update(Update::SeatNamed(request, Err(why)));
                }
            }
            Effect::Choose {
                seat,
                setting,
                harness,
            } => {
                let started = self
                    .tmux
                    .clone()
                    .ok_or_else(|| "the picker needs tmux".to_owned())
                    .and_then(|t| {
                        let launch = self.launch.clone();
                        choices::start(socket, t, launch, seat, setting, harness, tx)
                            .map_err(|e| format!("cannot start the picker: {e}"))
                    });
                if let Err(why) = started {
                    self.app.update(Update::SeatChosen(Err(why)));
                }
            }
            Effect::ChooseSkills(seat) => {
                let started = self
                    .tmux
                    .clone()
                    .ok_or_else(|| "the picker needs tmux".to_owned())
                    .and_then(|t| {
                        picker::start(socket, t, self.launch.clone(), seat, tx)
                            .map_err(|e| format!("cannot start the picker: {e}"))
                    });
                if let Err(why) = started {
                    self.app.update(Update::SeatChosen(Err(why)));
                }
            }
            Effect::LoadSeat(request, name, source) => {
                if let Err(e) = seat_create::load(socket, request, name, *source, tx) {
                    self.app.update(Update::SeatDefaults(
                        request,
                        Err(format!("cannot read seat defaults: {e}")),
                    ));
                }
            }
            Effect::CreateSeat(proposal, edit) => {
                let start = || {
                    let editor = if edit {
                        Some((
                            self.tmux.clone().ok_or("the seat editor needs tmux")?,
                            self.launch.clone(),
                        ))
                    } else {
                        None
                    };
                    seat_create::create(self.paths.clone(), socket, *proposal, editor, tx)
                        .map_err(|e| format!("cannot start seat creation: {e}"))
                };
                if let Err(why) = start() {
                    self.app.update(Update::SeatCreated(Err(why)));
                }
            }
            Effect::CreateQuickSeat => {
                let running = self
                    .app
                    .common
                    .agents
                    .iter()
                    .map(|a| a.id.clone())
                    .collect();
                if let Err(e) =
                    seat_create::create_quick(socket, self.launch.home.clone(), running, tx)
                {
                    self.app.update(Update::SeatCreated(Err(format!(
                        "cannot start seat creation: {e}"
                    ))));
                }
            }
            Effect::BriefNewSeat(name) => {
                if let Err(why) = self.brief_new_seat(name.as_str()) {
                    self.app.common.say(format!(
                        "started {name}; cannot open its message box: {why}"
                    ));
                }
            }
            Effect::Focus(id) => {
                if let Some(t) = &self.tmux {
                    if let Err(e) = t.set_focus(&id) {
                        self.app.common.said = Some(Err(e));
                    }
                }
                self.app.common.focus = Some(id);
            }
            Effect::Interrupt(id) => feed::call(
                socket,
                "interrupt",
                serde_json::json!({ "id": id }),
                tx,
                |r| {
                    Some(Update::Said(r.map(|i: Interrupted| {
                        match (i.held_until, i.kept) {
                            (Some(_), 0) => {
                                format!("interrupted {}; your next message goes first", i.id)
                            }
                            (_, 0) => format!("interrupted {}", i.id),
                            (_, kept) => format!(
                                "interrupted {}; it would not give back {}, which it runs next",
                                i.id,
                                super::messages(kept)
                            ),
                        }
                    })))
                },
            ),
            Effect::Send(agent, params) => {
                let answers = params.reply_to.clone();
                let value = serde_json::to_value(&params).unwrap_or_default();
                let target = agent.clone();
                let started = feed::try_call(socket, "send", value, tx, move |r| {
                    Some(Update::Sent(
                        target,
                        r.map(|s: Sent| match answers {
                            Some(open) => format!("{} answers {open}", s.id),
                            None => format!("{} sent to {}", s.id, s.to),
                        }),
                    ))
                });
                if let Err(e) = started {
                    self.app
                        .update(Update::Sent(agent, Err(format!("cannot start send: {e}"))));
                }
            }
            Effect::Copy(text) => {
                // Outside tmux the terminal itself is asked, here, between two frames.
                let asked = copy::osc52(&text).is_some_and(|ask| {
                    let mut out = std::io::stdout();
                    out.write_all(ask.as_bytes())
                        .and_then(|()| out.flush())
                        .is_ok()
                });
                // tmux and the display's program may wait: never on the drawing thread.
                let _ = std::thread::Builder::new()
                    .name("copy".into())
                    .spawn(move || {
                        let said = copy::to_clipboard(&text, asked).map(|()| copy::copied(&text));
                        let _ = tx.send(Update::Said(said));
                    });
            }
            Effect::Picture(agent) => {
                // wl-paste waits on whichever program holds the clipboard: never on the drawing thread.
                let _ = std::thread::Builder::new()
                    .name("picture".into())
                    .spawn(move || {
                        let _ = tx.send(Update::Picture(agent, picture::from_clipboard()));
                    });
            }
            Effect::StartDictation(id) => {
                let started = self
                    .voice
                    .start(id, self.paths, self.launch.path.clone(), tx);
                if let Err(why) = started {
                    self.app.update(Update::Dictated(id, Err(why)));
                }
            }
            Effect::KeepDictation(id) => self.voice.finish(id),
            Effect::DropDictation(id) => self.voice.cancel(id),
            Effect::Seen(with, up_to) => {
                let value = serde_json::json!({ "with": with, "up_to": up_to });
                feed::call(
                    socket,
                    "seen",
                    value,
                    tx,
                    move |r: Result<SeenResult, String>| {
                        r.err().map(|e| Update::NotSeen(with, up_to, e))
                    },
                );
            }
            Effect::Body(id, step, shown) => {
                let generation = shown.generation;
                let value = serde_json::to_value(StepBodyParams {
                    id: id.clone(),
                    step,
                    run: shown.run,
                })
                .unwrap_or_default();
                feed::call(
                    socket,
                    "trace.step",
                    value,
                    tx,
                    move |r: Result<StepBody, String>| {
                        Some(match r {
                            Ok(b) => Update::Body(id, step, generation, b.body),
                            Err(e) => Update::Said(Err(e)),
                        })
                    },
                );
            }
            Effect::Earlier(id, before, shown) => feed::earlier(socket, id, before, shown, tx),
            Effect::Run(run, args) => {
                if let Some(r) = self.running.take() {
                    r.stop();
                }
                self.running = command::start(&self.launch, run, args, tx);
            }
            Effect::Stop => {
                if let Some(r) = self
                    .running
                    .as_ref()
                    .filter(|r| Some(r.run) == self.app.ran.as_ref().map(|a| a.run))
                {
                    r.stop();
                }
            }
            Effect::ToggleTrace => self.arrange(toggle_trace),
            Effect::ToggleProfile => {
                let list_rows = agents::rows_needed(&self.app.common.agents);
                self.arrange(|t, launch| toggle_profile(t, launch, list_rows));
            }
            Effect::SecondTalk(id) => self.arrange(|t, launch| second_talk(t, launch, &id)),
            Effect::DefaultLayout => {
                let list_rows = agents::rows_needed(&self.app.common.agents);
                let named = panes::named(self.paths);
                self.arrange(|t, launch| {
                    let (_, notice) = default_layout(t, launch, list_rows, named)?;
                    notice.map_or(Ok("default layout".into()), Err)
                })
            }
            Effect::ListPanes => {
                let path = self.launch.path.clone().unwrap_or_default();
                self.app
                    .pick(programs(&path).into_iter().map(|(name, _)| name).collect());
            }
            Effect::OpenPane(name) => self.arrange(|t, launch| open_pane(t, launch, &name)),
            Effect::GoTalk { insert } => {
                match self
                    .tmux
                    .as_ref()
                    .ok_or("layout actions need tmux".to_owned())
                    .and_then(|t| go_talk(t, insert.then_some(TalkRequest::Insert), None))
                {
                    Ok(()) => self.draining_input = true,
                    Err(e) => self.app.common.said = Some(Err(e)),
                }
            }
            Effect::GoQuickTalk => {
                match self
                    .tmux
                    .as_ref()
                    .ok_or("layout actions need tmux".to_owned())
                    .and_then(|t| go_talk(t, Some(TalkRequest::Quick), Some(&self.launch)))
                {
                    Ok(()) => self.draining_input = true,
                    Err(e) => self.app.common.said = Some(Err(e)),
                }
            }
        }
    }

    fn focus_new_seat(&mut self, id: &str) -> Result<(), String> {
        if let Some(t) = &self.tmux {
            t.set_focus(id)?;
        }
        self.app.common.focus = Some(id.to_owned());
        Ok(())
    }

    fn brief_new_seat(&mut self, id: &str) -> Result<(), String> {
        self.focus_new_seat(id)?;
        if let Some(t) = &self.tmux {
            go_talk(t, Some(TalkRequest::Insert), Some(&self.launch))
        } else {
            self.follow();
            self.app.write();
            Ok(())
        }
    }

    /// Runs a layout action and shows what it says.
    fn arrange(&mut self, action: impl FnOnce(&Tmux, &Launch) -> Result<String, String>) {
        let said = match &self.tmux {
            Some(t) => action(t, &self.launch),
            None => Err("layout actions need tmux".into()),
        };
        self.app.common.said = Some(said);
    }
}

/// `w`: selects an open `atm-chat-NAME` pane, or opens one below the trace pane (else talk, else this pane)
/// and selects it.
fn open_pane(t: &Tmux, launch: &Launch, name: &str) -> Result<String, String> {
    choose_pane(
        &t.panes()?,
        &t.pane,
        name,
        |target| open_below(t, launch, target, name),
        |pane| t.select(pane),
    )
}

fn choose_pane(
    panes: &[Pane],
    caller: &str,
    name: &str,
    open: impl FnOnce(&str) -> Result<String, String>,
    select: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    // Like the default layout, use the first live match in the list of panes.
    if let Some(pane) = open_for(panes, name) {
        select(pane)?;
        return Ok(format!("{name} is open"));
    }
    let layout = classify(panes, caller);
    let target = layout
        .trace
        .as_deref()
        .or(layout.talk.as_deref())
        .unwrap_or(caller);
    let pane = open(target)?;
    select(&pane)?;
    Ok(format!("opened {name}"))
}

/// Opens `atm-chat-NAME` below `target`, at half its height and with this part's environment, leaving the
/// keyboard where it is. Returns the new pane, marked with its name.
fn open_below(t: &Tmux, launch: &Launch, target: &str, name: &str) -> Result<String, String> {
    let path = launch.path.clone().unwrap_or_default();
    let (_, exe) = programs(&path)
        .into_iter()
        .find(|(n, _)| n == name)
        .ok_or(format!("no atm-chat-{name} on PATH"))?;
    let pane = t.split_below(target, 50, &launch.program(&exe, &[]))?;
    marked(pane, |pane| t.mark_own(pane, name), |pane| t.close(pane))
}

fn toggle_trace(t: &Tmux, launch: &Launch) -> Result<String, String> {
    let layout = classify(&t.panes()?, &t.pane);
    match layout.trace {
        Some(trace) => t.close(&trace).map(|()| "trace closed".into()),
        None => {
            let target = layout.talk.unwrap_or_else(|| t.pane.clone());
            t.split(&target, 40, false, &launch.command(&["chat", "trace"]))
                .map(|_| "trace opened".into())
        }
    }
}

fn toggle_profile(t: &Tmux, launch: &Launch, list_rows: usize) -> Result<String, String> {
    let layout = classify(&t.panes()?, &t.pane);
    if let Some(profile) = layout.profile {
        t.close(&profile)?;
        return Ok("profile closed".into());
    }
    let agents = layout
        .agents
        .ok_or("no agents pane in this window; = puts the layout back")?;
    t.unzoom()?;
    let rows = profile_rows(t.rect(&agents)?.height, list_rows)
        .ok_or("the agents pane is too short to split")?;
    t.split_rows(&agents, rows, &launch.command(&["chat", "profile"]))?;
    Ok("profile opened".into())
}

/// Leave the list its drawn rows and keep Profile at its fixed height when there is room.
/// In a short column both parts can scroll, but each needs room for a body.
fn profile_rows(height: u16, list_rows: usize) -> Option<u16> {
    const MIN_PART: u16 = 3; // title, one body row, footer
    let max = height.checked_sub(1 + MIN_PART)?.min(PROFILE_ROWS);
    if max < MIN_PART {
        return None;
    }
    let spare = usize::from(height - 1).saturating_sub(list_rows);
    Some(spare.clamp(usize::from(5.min(max)), usize::from(max)) as u16)
}

fn second_talk(t: &Tmux, launch: &Launch, id: &str) -> Result<String, String> {
    let layout = classify(&t.panes()?, &t.pane);
    let target = layout.talk.unwrap_or_else(|| t.pane.clone());
    t.split(&target, 50, false, &launch.command(&["chat", "talk", id]))
        .map(|_| format!("talk pinned to {id} opened"))
}

/// Moves the cursor to the talk pane that follows, with a request if asked. Creating a seat can open a Talk
/// pane if the window has none; ordinary layout actions leave that choice to the user.
fn go_talk(t: &Tmux, request: Option<TalkRequest>, open: Option<&Launch>) -> Result<(), String> {
    let talk = match (classify(&t.panes()?, &t.pane).talk, open) {
        (Some(talk), _) => talk,
        (None, Some(launch)) => t.split_below(&t.pane, 50, &launch.command(&["chat", "talk"]))?,
        _ => return Err("no talk pane following in this window; = puts the layout back".into()),
    };
    match request {
        Some(TalkRequest::Quick) => t.select_quick_talk(&talk),
        Some(TalkRequest::Insert) => {
            t.set_insert(&talk)?;
            t.select(&talk)
        }
        None => t.select(&talk),
    }
}

/// Agents and Profile on the left, then Talk and Trace, and below Trace the panes of his own in `named` (see
/// [`panes::named`]) that are not open, one under the other in the order named (see [`open_in_order`]). Extra
/// chat parts go (the asking pane last, since it may be one); panes that are not parts stay. Returns the agents
/// pane, and why a named pane was not opened.
fn default_layout(
    t: &Tmux,
    launch: &Launch,
    list_rows: usize,
    named: Result<Vec<String>, String>,
) -> Result<(String, Option<String>), String> {
    t.unzoom()?;
    let panes = t.panes()?;
    let layout = classify(&panes, &t.pane);
    let cmd = |args: &[&str]| launch.command(args);
    let mine = layout.extra.contains(&t.pane);
    for pane in layout.extra.iter().filter(|p| **p != t.pane) {
        t.close(pane)?;
    }
    let parts = (&layout.agents, &layout.talk, &layout.trace);
    let (agents, trace) = if let (None, Some(talk), None) = parts {
        // Use the space the talk pane has before either split, not the whole window.
        let (agents_width, _, trace_width) = default_widths(t.rect(talk)?.width)
            .ok_or("the talk pane is too narrow to split into three parts")?;
        let agents = t.split_columns(talk, agents_width, true, &cmd(&["chat", "agents"]))?;
        match t.split_columns(talk, trace_width, false, &cmd(&["chat", "trace"])) {
            Ok(trace) => (agents, trace),
            Err(why) => {
                let _ = t.close(&agents);
                return Err(why);
            }
        }
    } else {
        let agents = match layout.agents {
            Some(a) => a,
            None => {
                let anchor = layout.talk.as_deref().unwrap_or(&t.pane);
                t.split(anchor, 25, true, &cmd(&["chat", "agents"]))?
            }
        };
        let talk = match layout.talk {
            Some(talk) => talk,
            None => t.split(&agents, 75, false, &cmd(&["chat", "talk"]))?,
        };
        let trace = match layout.trace {
            Some(trace) => trace,
            None => t.split(&talk, 40, false, &cmd(&["chat", "trace"]))?,
        };
        fit_default_widths(t, &agents, &talk, &trace, layout.profile.as_deref())?;
        (agents, trace)
    };
    let a = t.rect(&agents)?;
    let profile = layout.profile.as_deref();
    let column = profile
        .map(|p| t.rect(p))
        .transpose()?
        .and_then(|p| a.with_below(&p));
    let mut replaced = None;
    if let Some(column) = column {
        if let Some(rows) = profile_rows(column.height, list_rows) {
            // Resize the top pane against the profile just below it.
            t.resize_height(&agents, column.height - rows - 1)?;
        }
    } else if let Some(rows) = profile_rows(a.height, list_rows) {
        t.split_rows(&agents, rows, &cmd(&["chat", "profile"]))?;
        replaced = profile;
    }
    if let Some(profile) = replaced.filter(|p| *p != t.pane) {
        t.close(profile)?;
    }
    // Before this pane goes, if it does: nothing after that is carried out.
    let notice = match named {
        Ok(named) => {
            let faults = open_in_order(&named, &panes, &trace, |under, name| {
                open_below(t, launch, under, name)
            });
            (!faults.is_empty()).then(|| panes::setting_fault(&faults.join("; ")))
        }
        Err(why) => Some(why),
    };
    if mine || replaced == Some(&t.pane) {
        t.select(&agents)?;
        // This part goes, and the keyboard is in the agents part: that one says it in its place. A notice
        // that cannot be left there does not keep this pane open.
        if let Some(why) = &notice {
            let _ = t.notify(&agents, why);
        }
        t.close(&t.pane)?;
    }
    Ok((agents, notice))
}

/// Opens with `open` (the pane to open it below, its name) each pane of his own in `named` that is not open among
/// `panes`: below the nearest pane named before it that is open, one opened here counting, else below `under`.
/// So they stand in the order named, one closed and opened again goes back to its place, and `under` gives up
/// half its height only for one that has none open before it. Returns why any was not opened; the next goes
/// where that one would have.
fn open_in_order(
    named: &[String],
    panes: &[Pane],
    under: &str,
    mut open: impl FnMut(&str, &str) -> Result<String, String>,
) -> Vec<String> {
    let mut under = under.to_owned();
    let mut faults = Vec::new();
    for name in named {
        match open_for(panes, name) {
            Some(pane) => under = pane.to_owned(),
            None => match open(&under, name) {
                Ok(pane) => under = pane,
                Err(why) => faults.push(why),
            },
        }
    }
    faults
}

fn fit_default_widths(
    t: &Tmux,
    agents: &str,
    talk: &str,
    trace: &str,
    profile: Option<&str>,
) -> Result<(), String> {
    let (mut a, b, c) = (t.rect(agents)?, t.rect(talk)?, t.rect(trace)?);
    if let Some(profile) = profile {
        if let Some(column) = a.with_below(&t.rect(profile)?) {
            a = column;
        }
    }
    // Move only the two internal boundaries of the chat. If the parts aren't side by side (e.g. parts
    // started by hand), resizing might borrow from an unrelated pane; leave their sizes alone.
    if a.is_left_of(&b) && b.is_left_of(&c) {
        let width = u32::from(a.width) + u32::from(b.width) + u32::from(c.width) + 2;
        let (agents_width, talk_width, _) = u16::try_from(width)
            .ok()
            .and_then(default_widths)
            .ok_or("invalid width for three chat panes")?;
        t.resize_width(agents, agents_width)?;
        t.resize_width(talk, talk_width)?;
    }
    Ok(())
}

/// The left column gets one sixth, bounded for readability, and Trace gets two fifths of the rest.
/// Leave two columns for pane separators and at least one column for each part.
fn default_widths(width: u16) -> Option<(u16, u16, u16)> {
    if width < 5 {
        return None;
    }
    let agents = (width / 6).clamp(32, 80).min(width - 4);
    let rest = width - agents;
    let trace = ((u32::from(rest) * 2 / 5) as u16).clamp(1, rest - 3);
    Some((agents, rest - trace - 2, trace))
}

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::app::Mode;
    use crate::chat::fixtures::{app, key};
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::layout::Position;
    use ratatui::Terminal;

    #[test]
    fn choosing_a_pane_selects_the_first_match_without_opening_another() {
        let panes = ["%8", "%7"].map(|id| Pane {
            id: id.into(),
            part: String::new(),
            pin: String::new(),
            own: "diff".into(),
        });
        let mut selected = String::new();
        assert_eq!(
            choose_pane(
                &panes,
                "%2",
                "diff",
                |_| panic!("opened a duplicate"),
                |pane| {
                    selected = pane.to_owned();
                    Ok(())
                }
            ),
            Ok("diff is open".into())
        );
        assert_eq!(selected, "%8");
    }

    #[test]
    fn each_named_pane_opens_below_the_named_pane_before_it() {
        // The window's panes of his own, as (id, name); %3 is the trace pane. Returns the pane each missing one
        // was opened below, and why any was not opened.
        let opened = |named: &[&str], open: &[(&str, &str)], missing: &str| {
            let named: Vec<String> = named.iter().map(|n| (*n).to_owned()).collect();
            let panes: Vec<Pane> = open
                .iter()
                .map(|(id, own)| Pane {
                    id: (*id).to_owned(),
                    part: String::new(),
                    pin: String::new(),
                    own: (*own).to_owned(),
                })
                .collect();
            let mut asked: Vec<(String, String)> = Vec::new();
            let faults = open_in_order(&named, &panes, "%3", |under, name| {
                asked.push((under.to_owned(), name.to_owned()));
                if name == missing {
                    return Err(format!("no atm-chat-{name} on PATH"));
                }
                Ok(format!("%{}", 9 + asked.len()))
            });
            (asked, faults)
        };
        let below = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(under, name)| ((*under).to_owned(), (*name).to_owned()))
                .collect()
        };
        let (asked, faults) = opened(&["files", "diff", "prs"], &[], "");
        assert_eq!(
            asked,
            below(&[("%3", "files"), ("%10", "diff"), ("%11", "prs")]),
            "only the first splits the trace pane, %3: they stand in the order named"
        );
        assert!(faults.is_empty());
        // One that does not open leaves the next where it would have gone, and says why.
        let (asked, faults) = opened(&["files", "diff", "prs"], &[], "diff");
        assert_eq!(
            asked,
            below(&[("%3", "files"), ("%10", "diff"), ("%10", "prs")])
        );
        assert_eq!(faults, ["no atm-chat-diff on PATH"]);
        let (asked, faults) = opened(&["files", "diff"], &[], "files");
        assert_eq!(asked, below(&[("%3", "files"), ("%3", "diff")]));
        assert_eq!(faults, ["no atm-chat-files on PATH"]);
        assert!(opened(&[], &[], "").0.is_empty());

        // One closed and opened again by = goes back to its place: below the named pane before it that is
        // open, and the trace pane is left whole.
        let (asked, _) = opened(&["files", "diff"], &[("%7", "files")], "");
        assert_eq!(asked, below(&[("%7", "diff")]), "the lower one again");
        let (asked, _) = opened(&["files", "diff"], &[("%8", "diff")], "");
        assert_eq!(asked, below(&[("%3", "files")]), "the upper one again");
        let (asked, _) = opened(
            &["files", "diff", "prs"],
            &[("%7", "files"), ("%9", "prs")],
            "",
        );
        assert_eq!(asked, below(&[("%7", "diff")]), "the middle one again");
        // The nearest before it, and one opened by this same = counts.
        let (asked, _) = opened(&["files", "diff", "prs", "log"], &[("%8", "diff")], "");
        assert_eq!(
            asked,
            below(&[("%3", "files"), ("%8", "prs"), ("%11", "log")])
        );
        // His other panes are no place for one.
        let (asked, _) = opened(&["files", "diff"], &[("%7", "files"), ("%5", "")], "");
        assert_eq!(asked, below(&[("%7", "diff")]));
        assert!(
            opened(&["files", "diff"], &[("%7", "files"), ("%8", "diff")], "")
                .0
                .is_empty()
        );
    }

    #[test]
    fn layout_widths_fit_the_talk_pane_including_two_separators() {
        assert_eq!(default_widths(600), Some((80, 310, 208)));
        assert_eq!(default_widths(480), Some((80, 238, 160)));
        assert_eq!(default_widths(200), Some((33, 99, 66)));
        assert_eq!(default_widths(100), Some((32, 39, 27)));
        assert_eq!(default_widths(30), Some((26, 1, 1)));
        assert_eq!(default_widths(5), Some((1, 1, 1)));
        assert_eq!(default_widths(4), None);
    }

    #[test]
    fn profile_uses_up_to_twenty_rows_without_squeezing_out_the_list() {
        assert_eq!(profile_rows(120, 23), Some(20));
        assert_eq!(profile_rows(44, 23), Some(20));
        assert_eq!(profile_rows(43, 23), Some(19));
        assert_eq!(profile_rows(24, 23), Some(5));
        assert_eq!(profile_rows(7, 10), Some(3));
        assert_eq!(profile_rows(6, 10), None);
    }

    #[test]
    fn first_key_or_paste_after_a_regular_poll_needs_a_refresh() {
        let input = [
            Event::Key(key(KeyCode::Char('?'))),
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Backspace,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            )),
            Event::Paste("?\n".into()),
        ];
        for event in input {
            assert_eq!(
                [
                    needs_input_poll(false, &event),
                    needs_input_poll(true, &event)
                ],
                [true, false],
                "{event:?}"
            );
        }
    }

    #[test]
    fn non_input_does_not_refresh_tmux() {
        for event in [
            Event::FocusGained,
            Event::FocusLost,
            Event::Resize(80, 24),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('?'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
        ] {
            assert!(!needs_input_poll(false, &event), "{event:?}");
            assert!(!needs_input_poll(true, &event), "{event:?}");
        }
    }

    #[test]
    fn pending_handover_discards_only_keys_and_paste() {
        for event in [
            Event::Key(key(KeyCode::Char('w'))),
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('w'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
            Event::Paste("what is the load?".into()),
        ] {
            assert!(discard_queued_input(true, &event), "{event:?}");
            assert!(!discard_queued_input(false, &event), "{event:?}");
        }
        for event in [
            Event::FocusGained,
            Event::FocusLost,
            Event::Resize(80, 24),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        ] {
            assert!(!discard_queued_input(true, &event), "{event:?}");
        }
    }

    #[test]
    fn focus_events_hide_and_restore_the_composer_cursor_without_changing_the_draft() {
        let mut app = app(Kind::Talk);
        terminal_event(&mut app, Event::Key(key(KeyCode::Char('i'))));
        terminal_event(&mut app, Event::Paste("a界".into()));
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();

        // No focus notification is required to show the cursor after starting.
        term.draw(|f| draw(&mut app, f)).unwrap();
        term.backend_mut().assert_cursor_position((7, 17));
        let drawn = term.backend().buffer().clone();
        assert_eq!(drawn[(5, 17)].symbol(), "界");
        assert_eq!(drawn[(7, 17)].symbol(), " ");

        terminal_event(&mut app, Event::FocusLost);
        term.set_cursor_position(Position::ORIGIN).unwrap();
        term.draw(|f| draw(&mut app, f)).unwrap();
        term.backend_mut().assert_cursor_position(Position::ORIGIN);
        assert_eq!(term.backend().buffer(), &drawn);

        terminal_event(&mut app, Event::FocusGained);
        term.draw(|f| draw(&mut app, f)).unwrap();
        term.backend_mut().assert_cursor_position((7, 17));
        assert_eq!(app.common.mode, Mode::Insert);
    }

    #[test]
    fn both_footer_prompts_show_a_terminal_cursor_only_while_focused() {
        for (kind, mode, col) in [
            (Kind::Agents, Mode::Jump("ch".into()), 11),
            (Kind::Talk, Mode::Search("ch".into()), 12),
            (Kind::Trace, Mode::Command("status".into()), 9),
        ] {
            let mut app = app(kind);
            app.common.mode = mode;
            let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
            term.draw(|f| draw(&mut app, f)).unwrap();
            term.backend_mut().assert_cursor_position((col, 19));
            assert_eq!(term.backend().buffer()[(col, 19)].symbol(), " ");

            terminal_event(&mut app, Event::FocusLost);
            term.set_cursor_position(Position::ORIGIN).unwrap();
            term.draw(|f| draw(&mut app, f)).unwrap();
            term.backend_mut().assert_cursor_position(Position::ORIGIN);
        }
    }
}
