//! Opt-in differential judge. Record on the old conversation, check on the new one.
//! The alphabet, ordering, cells and observed runner decisions are all part of the recording.

use super::app::{draw, App, Effect, Kind, Mode};
use super::feed::{Stream, Update};
use super::fixtures::{key, message, status, working};
use super::picture::Picture;
use super::seat_create::Proposal;
use super::text::REPLAY_NOW;
use super::tmux::TalkRequest;
use atm_core::message::{Firing, Image, Message};
use atm_protocol::{Hold, StatusLine, Work};
use ratatui::backend::{Backend, TestBackend};
use ratatui::buffer::Cell;
use ratatui::crossterm::event::{
    KeyCode as K, KeyEvent, KeyModifiers as Mods, MouseButton as B, MouseEvent, MouseEventKind as M,
};
use ratatui::layout::Position;
use ratatui::Terminal;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const START: u64 = 1_700_000_000_000;
const WIDTHS: [u16; 8] = [20, 23, 24, 39, 40, 41, 80, 200];

struct Random(u64);
impl Random {
    fn n(&mut self, count: u64) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % count) as usize
    }
    fn one<'a, T>(&mut self, choices: &'a [T]) -> &'a T {
        &choices[self.n(choices.len() as u64)]
    }
}

// One line per observable or terminal row; runs of identical cells are lossless, including the
// trailing cell of a wide glyph. A mismatch shows the old and new rows, not just their hashes.
fn cells(row: &[Cell]) -> String {
    let mut out = String::new();
    let mut style = None;
    let mut i = 0;
    while i < row.len() {
        let c = &row[i];
        if style != Some(c.style()) {
            style = Some(c.style());
            write!(
                out,
                " {{{:?};{:?};{:?};{:?}}}",
                c.fg, c.bg, c.underline_color, c.modifier
            )
            .unwrap();
        }
        let n = row[i..].iter().take_while(|next| *next == c).count();
        if n > 1 {
            write!(out, " {n}*").unwrap();
        }
        if c.skip {
            out.push('~');
        }
        write!(out, "{:?}", c.symbol()).unwrap();
        i += n;
    }
    out
}

enum Tape {
    Record(BufWriter<File>),
    Check(BufReader<File>),
}
struct Judge {
    tape: Tape,
    run: String,
    runs: usize,
    step: usize,
    total: usize,
    event: String,
    scratch: tempfile::TempDir,
}
impl Judge {
    fn line(&mut self, name: &str, actual: &str) {
        match &mut self.tape {
            Tape::Record(file) => writeln!(file, "{actual}").unwrap(),
            Tape::Check(file) => {
                let mut old = String::new();
                let n = file.read_line(&mut old).unwrap();
                if n == 0 || old.strip_suffix('\n') != Some(actual) {
                    panic!(
                        "replay {} step {} event {}: {name}\nrecord: {}\nactual: {actual}",
                        self.run,
                        self.step,
                        self.event,
                        if n == 0 {
                            "<EOF>"
                        } else {
                            old.trim_end_matches('\n')
                        }
                    );
                }
            }
        }
    }
    fn clean(&self, text: String) -> String {
        text.replace(self.scratch.path().to_str().unwrap(), "<pictures>")
    }
    fn start(&mut self, name: &str, seed: u64, vim: bool) -> Driver<'_> {
        self.runs += 1;
        self.step = 0;
        self.run = format!("{name} seed={seed}");
        self.event = "new".to_owned();
        self.line("run", &format!("RUN {}", self.run));
        let mut app = App::new(Kind::Talk, None, true);
        if !vim {
            app.test_box(None);
        }
        Driver {
            judge: self,
            app,
            size: (80, 20),
            now: START,
            last: Vec::new(),
        }
    }
    fn finish(&mut self) {
        match &mut self.tape {
            Tape::Record(file) => file.flush().unwrap(),
            Tape::Check(file) => assert!(
                file.fill_buf().unwrap().is_empty(),
                "unconsumed recording after {}",
                self.run
            ),
        }
        eprintln!("chat replay: {} runs, {} events", self.runs, self.total);
    }
}

struct Driver<'a> {
    judge: &'a mut Judge,
    app: App,
    size: (u16, u16),
    now: u64,
    // Text of the last frame: a script locates what a mouse user can actually see.
    last: Vec<Vec<String>>,
}
impl Driver<'_> {
    fn event(&mut self, what: String, act: impl FnOnce(&mut App, u64) -> Vec<Effect>) {
        self.now += 17;
        REPLAY_NOW.set(Some(self.now));
        self.judge.step += 1;
        self.judge.total += 1;
        self.judge.event = what;
        let effects = act(&mut self.app, self.now);
        // This is a taking read in the runner; record the answer and perform its successful handover.
        let ready = self.app.take_ready_quick();
        if let Some((name, text)) = &ready {
            self.app.common.focus = Some(name.to_string());
            self.app.switched();
            self.app.brief_quick(name, text);
        }
        let (w, h) = self.size;
        let hidden = Position::new(u16::MAX, u16::MAX);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        // A new TestBackend does not expose its show/hide flag. A hidden frame leaves this
        // impossible position alone; a frame with a visible cursor always sets a pane position.
        term.backend_mut().set_cursor_position(hidden).unwrap();
        let frame = term.draw(|f| draw(&mut self.app, f)).unwrap();
        let rows = frame.buffer.content.chunks(usize::from(w));
        self.last = rows
            .clone()
            .map(|r| r.iter().map(|c| c.symbol().to_owned()).collect())
            .collect();
        let drawn: Vec<_> = rows.map(cells).collect();
        let at = term.backend_mut().get_cursor_position().unwrap();
        let cursor = (at != hidden).then_some(at);
        let a = &self.app;
        let meta = self.judge.clean(format!("step {} {:?} {}x{} @{}; kind={:?} agent={:?} mode={:?} cursor={cursor:?} bar={:?}; effects={effects:?}; streams={:?}; links={:?}; dictating={} deadline={:?} ready={ready:?} command={:?} list_rows={}; last={:?}",
            self.judge.step, self.judge.event,w,h,self.now,a.kind(),a.common.agent(),a.common.mode,a.cursor_bar(),a.streams(),a.links(),a.dictating(),a.held_space_left(self.now),a.ran.as_ref().map(|r|r.run),super::agents::rows_needed(&a.common.agents),self.last.last().unwrap().concat().trim_end()));
        self.judge.line("runner", &meta);
        for (y, row) in drawn.iter().enumerate() {
            self.judge.line(&format!("row {y}"), row);
        }
    }
    fn key(&mut self, k: KeyEvent) {
        self.event(format!("key {k:?}"), |a, now| a.key_at(k, now));
    }
    fn keys(&mut self, s: &str) {
        for c in s.chars() {
            self.key(key(K::Char(c)));
        }
    }
    fn code(&mut self, k: K) {
        self.key(key(k));
    }
    fn paste(&mut self, s: &str) {
        self.event(format!("paste {s:?}"), |a, _| a.paste(s));
    }
    fn update(&mut self, u: Update) {
        self.event(self.judge.clean(format!("update {u:?}")), |a, _| {
            a.update(u)
        });
    }
    fn msg(&mut self, agent: &str, m: Message) {
        self.update(Update::Message(agent.to_owned(), m));
    }
    fn sent(&mut self, agent: &str, ok: bool) {
        self.update(Update::Sent(
            agent.into(),
            if ok {
                Ok("delivered".into())
            } else {
                Err("refused".into())
            },
        ));
    }
    fn tick(&mut self, jump: u64) {
        self.now += jump;
        self.event(format!("tick +{jump}"), |a, n| a.tick(n));
    }
    fn switch(&mut self, agent: Option<&str>) {
        self.event(format!("focus {agent:?}"), |a, _| {
            let before = a.common.agent().map(str::to_owned);
            a.common.focus = agent.map(str::to_owned);
            if before.as_deref() != a.common.agent() {
                a.switched();
            }
            Vec::new()
        });
    }
    fn resize(&mut self, w: u16, h: u16) {
        self.size = (w, h);
        self.event(format!("resize {w}x{h}"), |_, _| Vec::new());
    }
    fn shown(&mut self, shown: bool) {
        self.event(format!("shown {shown}"), |a, _| {
            a.common.shown = shown;
            Vec::new()
        });
    }
    fn focused(&mut self, focused: bool) {
        self.event(format!("terminal focus {focused}"), |a, _| {
            a.common.terminal_focused = focused;
            Vec::new()
        });
    }
    fn request(&mut self, req: TalkRequest) {
        self.event(format!("pane {req:?}"), |a, _| a.talk_request(req));
    }
    fn pane_names(&mut self) {
        self.event("list panes".into(), |a, _| {
            a.pick(vec!["logs".into(), "build".into()]);
            Vec::new()
        });
    }
    fn mouse(&mut self, kind: M, (column, row): (u16, u16), modifiers: Mods) {
        let m = MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        self.event(format!("mouse {m:?}"), |a, _| a.mouse(m));
    }
    fn locate(&self, text: &str) -> (u16, u16) {
        let wanted: Vec<_> = text.chars().map(|c| c.to_string()).collect();
        for (y, row) in self.last.iter().enumerate() {
            if let Some(x) = row.windows(wanted.len()).position(|w| w == wanted) {
                return (x as u16, y as u16);
            }
        }
        panic!(
            "{} step {}: {text:?} is offscreen: {:?}",
            self.judge.run,
            self.judge.step,
            self.last.iter().map(|r| r.concat()).collect::<Vec<_>>()
        );
    }
    fn click(&mut self, text: &str) {
        let at = self.locate(text);
        self.mouse(M::Down(B::Left), at, Mods::NONE);
        self.mouse(M::Up(B::Left), at, Mods::NONE);
    }
    fn picture(&mut self, agent: &str, n: usize) {
        let path = self.judge.scratch.path().join(format!("{n}.png"));
        std::fs::write(&path, super::picture::PNG).unwrap();
        self.update(Update::Picture(
            agent.into(),
            Ok(Picture {
                path,
                media_type: "image/png",
                bytes: 1600,
            }),
        ));
    }
    fn begin(&mut self) {
        self.update(Update::Status(statuses(0)));
        self.switch(Some("chief"));
    }
}

fn statuses(bits: usize) -> StatusLine {
    let mut s = status(
        "chief",
        if bits & 1 == 0 {
            Work::Idle
        } else {
            working(START - 45_000, "reviewing rows")
        },
    );
    s.untaken = if bits & 2 == 0 {
        vec!["m1".into(), "m3".into()]
    } else {
        vec![]
    };
    if bits & 4 != 0 {
        s.blocked = vec!["m2".into(), "m4".into()];
    }
    s.unseen = ((bits >> 3) % 4) as u64;
    if bits & 32 != 0 {
        s.hold = Some(Hold {
            by: "@me".parse().unwrap(),
            until: START + 44_000,
            kept: (bits >> 2) % 5,
        });
    }
    let mut agents = vec![s, status("reviewer", Work::Idle)];
    if bits & 64 != 0 {
        agents.push(status("helper", Work::Idle));
    }
    StatusLine {
        agents,
        ..Default::default()
    }
}

fn row(n: usize, flavor: usize) -> Message {
    let id = format!("m{n}");
    let older = format!("m{}", n.saturating_sub(2).max(1));
    let mut m = message(
        &id,
        "chief",
        "@me",
        "A **wide** 界 line with [the link](https://example.org/two) and `code`.\nNext line.",
    );
    m.at = START - ((n % 3) as u64) * 86_400_000;
    match flavor % 10 {
        0 => {
            m.from = "@me".parse().unwrap();
            m.to = "chief".parse().unwrap();
            m.body = format!("my note {n}");
        }
        1 => m.body = "line\n".repeat(31),
        2 => m.notice = true,
        3 => {
            m.firing = Some(Firing {
                schedule: "s8".parse().unwrap(),
                for_: "@me".parse().unwrap(),
                due: START,
                attempt: 1,
                check: None,
            })
        }
        4 => m.edits = older.parse().ok(),
        5 => m.withdrawn = true,
        6 => m.reply_to = older.parse().ok(),
        7 => m.images.push(Image {
            number: 1,
            media_type: "image/png".into(),
            bytes: 42,
        }),
        8 => m.blocker = true,
        _ => (),
    }
    m
}

fn draft_flow(d: &mut Driver) {
    d.begin();
    d.resize(80, 30);
    d.update(Update::Status(statuses(45)));
    d.msg("chief", row(1, 0));
    d.msg("chief", row(2, 8));
    d.click("my note 1");
    d.keys("e");
    d.paste(" revision");
    d.code(K::Enter);
    d.paste(" while waiting");
    d.sent("chief", false);
    d.code(K::Enter);
    d.sent("chief", true);
    d.code(K::Esc);
    d.click("my note 1");
    d.keys("e");
    d.update(Update::Status(statuses(47)));
    d.code(K::Enter);
    d.key(KeyEvent::new(K::Char('u'), Mods::CONTROL));
    d.code(K::Esc);
    d.click("the link");
    d.keys("r");
    d.paste("reply :mus");
    d.code(K::BackTab);
    d.code(K::Tab);
    d.code(K::Enter);
    d.keys("\\");
    d.code(K::Enter);
    d.paste("new line");
    d.code(K::Enter);
    d.keys("!");
    d.code(K::Enter);
    d.sent("chief", false);
    d.key(KeyEvent::new(K::Enter, Mods::ALT));
    d.sent("chief", true);
    d.paste("/model");
    d.code(K::Enter);
    d.update(Update::SeatChosen(Ok(Some("saved".into()))));
    d.keys("i");
    d.paste("keep chief's draft");
    d.switch(Some("reviewer"));
    d.paste("other draft");
    d.switch(Some("chief"));
    d.code(K::Esc);
    d.keys(" ");
    d.update(Update::DictationPreview(1, "first live words".into()));
    d.update(Update::DictationPreview(1, "other words".into()));
    d.switch(Some("reviewer"));
    d.code(K::Enter);
    d.update(Update::Transcribing(1));
    d.update(Update::Dictated(1, Ok("final words".into())));
    d.switch(Some("chief"));
    d.keys("i");
    d.paste("");
    d.picture("chief", 0);
    d.code(K::Enter);
    d.paste("meanwhile");
    d.picture("chief", 1);
    d.sent("chief", false);
    d.key(KeyEvent::new(K::Enter, Mods::ALT));
    d.sent("chief", true);
    d.update(Update::Lost("disconnected".into()));
    d.tick(2100);
    d.update(Update::Status(statuses(8)));
}
fn reader_flow(d: &mut Driver) {
    d.begin();
    d.resize(41, 11);
    d.update(Update::Status(statuses(13)));
    for n in 201..=400 {
        d.msg(
            "chief",
            message(&format!("m{n}"), "chief", "@me", "short row"),
        );
    }
    d.keys("/earlier");
    d.code(K::Enter);
    d.update(Update::Reset(Stream::History("chief".into(), 400)));
    for n in 1..=400 {
        d.msg(
            "chief",
            message(
                &format!("m{n}"),
                "chief",
                "@me",
                if n == 152 || n == 180 {
                    "earlier match"
                } else {
                    "short row"
                },
            ),
        );
    }
    d.keys("nN");
    d.code(K::Esc);
    d.code(K::End);
    d.mouse(M::ScrollUp, (7, 4), Mods::NONE);
    d.mouse(M::ScrollDown, (7, 4), Mods::NONE);
    d.shown(false);
    d.msg("chief", row(401, 7));
    d.tick(3000);
    d.shown(true);
    d.tick(0);
    d.tick(2100);
    d.update(Update::NotSeen(
        "chief".into(),
        "m401".into(),
        "refused".into(),
    ));
    d.tick(0);
    d.tick(2110);
    d.resize(80, 35);
    d.msg("chief", row(402, 9));
    let at = d.locate("wide");
    d.mouse(M::Down(B::Left), at, Mods::NONE);
    d.mouse(M::Drag(B::Left), (at.0 + 7, at.1), Mods::NONE);
    d.mouse(M::Up(B::Left), (at.0 + 7, at.1), Mods::NONE);
    d.click("Next line.");
    d.keys("y");
    d.focused(false);
    d.focused(true);
    for (i, w) in WIDTHS.into_iter().enumerate() {
        d.resize(w, 3 + 6 * i as u16);
        d.keys("/wide");
        d.code(K::Enter);
        d.keys("n");
        d.code(K::Esc);
    }
}
fn vim_flow(d: &mut Driver) {
    d.begin();
    d.msg("chief", row(1, 0));
    d.msg("chief", row(2, 6));
    d.keys("kr");
    d.paste("é\n:mus suffix");
    for _ in 0..7 {
        d.code(K::Left);
    }
    d.code(K::Tab);
    d.code(K::Enter);
    d.code(K::Esc);
    d.keys("u");
    d.key(KeyEvent::new(K::Char('r'), Mods::CONTROL));
    d.code(K::PageUp);
    d.code(K::PageDown);
    d.keys("gg0v$");
    d.code(K::Esc);
    d.keys("R");
    d.paste("xyz");
    d.code(K::Esc);
    d.keys("A\\");
    d.code(K::Enter);
    d.paste("last");
    d.code(K::Enter);
    d.paste("next");
    d.sent("chief", false);
    d.key(KeyEvent::new(K::Enter, Mods::ALT));
    d.sent("chief", true);
    d.code(K::Esc);
    d.code(K::Esc);
    d.keys(" ");
    d.update(Update::DictationPreview(1, "preview".into()));
    d.code(K::Enter);
    d.update(Update::Dictated(1, Ok("final".into())));
    d.keys("a!");
    d.request(TalkRequest::Quick);
    d.paste("brief");
    d.update(Update::SeatCreated(Ok(Some("helper".parse().unwrap()))));
    d.update(Update::Status(statuses(64)));
}

fn alphabet() -> Vec<KeyEvent> {
    let mut keys = "0123456789jkJKgnNG#:f/ ?cdstp=oOCwviureayqRhA$\\界σ"
        .chars()
        .map(|c| key(K::Char(c)))
        .collect::<Vec<_>>();
    keys.extend(
        [
            K::Enter,
            K::Esc,
            K::Tab,
            K::BackTab,
            K::Backspace,
            K::Delete,
            K::Left,
            K::Right,
            K::Up,
            K::Down,
            K::Home,
            K::End,
            K::PageUp,
            K::PageDown,
            K::F(2),
        ]
        .map(key),
    );
    keys.extend(
        "cduwnpjrv "
            .chars()
            .map(|c| KeyEvent::new(K::Char(c), Mods::CONTROL)),
    );
    keys.extend(
        [
            (K::Enter, Mods::ALT),
            (K::Enter, Mods::SHIFT),
            (K::Enter, Mods::CONTROL),
            (K::Esc, Mods::ALT),
            (K::Tab, Mods::SHIFT),
            (K::Down, Mods::ALT),
            (K::Char('j'), Mods::CONTROL | Mods::ALT),
            (K::Char(' '), Mods::ALT),
            (K::Char('n'), Mods::ALT),
        ]
        .map(|(k, m)| KeyEvent::new(k, m)),
    );
    keys
}
fn defaults() -> Update {
    Update::SeatDefaults(
        2,
        Ok(Box::new(Proposal {
            name: "helper".parse().unwrap(),
            config: Default::default(),
            responsibilities: "help".into(),
            section_title: None,
            start_dir: "/work".into(),
        })),
    )
}
// These are all the reachable Talk modes. RenameSection, Usage and ConfirmStop belong to Agents.
// Reopen by the real events for *each* key: a key that closes a sheet must not move the next case to Normal.
fn enter_mode(d: &mut Driver, mode: &str) {
    d.begin();
    match mode {
        "normal" => (),
        "insert" => d.keys("i"),
        "jump" => d.keys("f"),
        "search" => d.keys("/"),
        "help" => d.keys("?"),
        "command" => d.keys(":"),
        "prefix-d" => d.keys("d"),
        "prefix-c" => d.keys("c"),
        "count" => d.keys("3"),
        "output" => {
            d.keys(":");
            d.paste("status");
            d.code(K::Enter);
            d.keys(":");
        }
        "pick" => {
            d.keys("w");
            d.pane_names();
        }
        "emoji" => {
            d.keys("i");
            d.paste(":mus");
        }
        "choose" => {
            d.keys("i");
            d.paste("/model");
            d.code(K::Enter);
        }
        "recording" | "transcribing" => {
            d.keys(" ");
            if mode == "transcribing" {
                d.code(K::Enter);
            }
        }
        "quick" | "finishing-quick" => {
            d.keys("C");
            if mode == "finishing-quick" {
                d.update(Update::SeatCreated(Ok(Some("helper".parse().unwrap()))));
            }
        }
        "naming" | "name" | "load" | "confirm" | "creating" | "finishing" => {
            d.keys("o");
            if mode == "name" {
                d.update(Update::SeatNamed(1, Err("no popup".into())));
            } else if mode != "naming" {
                d.update(Update::SeatNamed(1, Ok(Some("helper".parse().unwrap()))));
                if mode != "load" {
                    d.update(defaults());
                    if mode != "confirm" {
                        d.code(K::Enter);
                        if mode == "finishing" {
                            d.update(Update::SeatCreated(Ok(Some("helper".parse().unwrap()))));
                        }
                    }
                }
            }
        }
        "vim-i" | "vim-normal" | "vim-visual" | "vim-replace" | "vim-wait" => {
            d.keys("i");
            d.paste("a\nb");
            if mode != "vim-i" {
                d.code(K::Esc);
                d.keys(match mode {
                    "vim-visual" => "v",
                    "vim-replace" => "R",
                    "vim-wait" => "f",
                    _ => "",
                });
            }
        }
        other => panic!("unknown mode {other}"),
    }
    let entered = match &d.app.common.mode {
        Mode::Normal => matches!(mode, "normal" | "count" | "prefix-d" | "prefix-c"),
        Mode::Insert => mode == "insert" || mode == "emoji" || mode.starts_with("vim-"),
        Mode::Jump(_) => mode == "jump",
        Mode::Search(_) => mode == "search",
        Mode::NamingSeat(..) => mode == "naming",
        Mode::NameSeat { .. } => mode == "name",
        Mode::LoadSeat(_) => mode == "load",
        Mode::ConfirmSeat(_) => mode == "confirm",
        Mode::CreatingSeat(kept) => {
            if kept.is_some() {
                mode == "quick"
            } else {
                mode == "creating"
            }
        }
        Mode::FinishingSeat(_, kept) => {
            if kept.is_some() {
                mode == "finishing-quick"
            } else {
                mode == "finishing"
            }
        }
        Mode::Choosing => mode == "choose",
        Mode::Help => mode == "help",
        Mode::Command(_) => mode == "command",
        Mode::Output => mode == "output",
        Mode::Pick(..) => mode == "pick",
        Mode::Dictate { recording, .. } => {
            if recording.is_some() {
                mode == "recording"
            } else {
                mode == "transcribing"
            }
        }
        _ => false,
    };
    assert!(entered, "{mode}: {:?}", d.app.common.mode);
}
fn random_flow(d: &mut Driver, mut rng: Random, keys: &[KeyEvent]) {
    d.begin();
    for step in 0..256 {
        let agent = *rng.one(&["chief", "chief", "reviewer"]);
        let id = 1 + rng.n(18);
        let ok = rng.n(2) == 0;
        match rng.n(48) {
            0..=9 => d.key(*rng.one(keys)),
            10..=12 => d.keys(rng.one(&["i", "jk", "2k", "\\", "/", "r", " ", "C", "e", "n", "?"])),
            13..=14 => d.paste(rng.one(&[
                "",
                "a界b",
                ":musc",
                "\\",
                "/model",
                " \n multi\n",
                "e\u{301} 👩‍💻",
                ":ta",
            ])),
            15..=18 => d.msg(agent, row(id, rng.n(10))),
            19 => d.update(Update::Status(statuses(rng.n(128)))),
            20 => d.update(Update::Reset(Stream::History(
                agent.into(),
                *rng.one(&[200, 400, 800]),
            ))),
            21 => d.update(Update::Lost("connection lost".into())),
            22 => d.sent(agent, ok),
            23 => d.update(Update::NotSeen(
                agent.into(),
                format!("m{id}"),
                "offline".into(),
            )),
            24 => d.tick(*rng.one(&[0, 1, 299, 300, 400, 1999, 2000, 5000])),
            25 => d.resize(*rng.one(&WIDTHS), 3 + rng.n(48) as u16),
            26 => d.switch(*rng.one(&[None, Some("chief"), Some("reviewer")])),
            27 => d.shown(ok),
            28 => d.focused(ok),
            29..=32 => {
                let b = *rng.one(&[B::Left, B::Middle, B::Right]);
                let m = *rng.one(&[
                    M::Down(b),
                    M::Drag(b),
                    M::Up(b),
                    M::ScrollUp,
                    M::ScrollDown,
                    M::ScrollRight,
                    M::ScrollLeft,
                    M::Moved,
                ]);
                let at = (rng.n(d.size.0.into()) as u16, rng.n(d.size.1.into()) as u16);
                d.mouse(
                    m,
                    at,
                    *rng.one(&[
                        Mods::NONE,
                        Mods::NONE,
                        Mods::CONTROL,
                        Mods::SHIFT,
                        Mods::ALT,
                    ]),
                );
            }
            33 => d.picture(agent, step),
            34 => d.update(Update::Picture(agent.into(), Err("clipboard empty".into()))),
            35 => d.update(Update::DictationPreview(1, "live words".into())),
            36 => d.update(Update::Transcribing(1)),
            37 => d.update(Update::Dictated(
                1,
                if ok {
                    Ok("final words".into())
                } else {
                    Err("no words".into())
                },
            )),
            38 => d.update(Update::Said(if ok {
                Ok("done".into())
            } else {
                Err("not now".into())
            })),
            39 => d.request(if ok {
                TalkRequest::Insert
            } else {
                TalkRequest::Quick
            }),
            40 => d.update(Update::SeatChosen(Ok(None))),
            41 => d.update(Update::SeatCreated(if ok {
                Ok(Some("helper".parse().unwrap()))
            } else {
                Err("refused".into())
            })),
            42 => d.update(Update::Reset(Stream::Status)),
            43 => d.code(K::Esc),
            44 => d.code(K::Enter),
            45 => d.update(Update::Output(1, "a row".into(), !ok)),
            46 => d.update(Update::Ran(1, Ok(()))),
            _ => d.event("pane notice".into(), |a, _| {
                a.told("pane changed".into());
                Vec::new()
            }),
        }
    }
}

// Keep the rest of the tape as the original prefix; these runs probe both sides of each boundary.
fn boundary_sweep(j: &mut Judge) {
    for state in ["multiline", "reply", "preview", "emoji", "match"] {
        let mut d = j.start(&format!("resize {state}"), 0, false);
        d.begin();
        d.msg("chief", row(1, 9));
        match state {
            "multiline" => {
                d.keys("i");
                d.paste("first line\na long middle line with a wide character 界\nlast line");
            }
            "reply" => {
                d.click("wide");
                d.keys("r");
                d.paste("a reply");
            }
            "preview" => {
                d.keys(" ");
                d.update(Update::DictationPreview(1, "words so far".into()));
            }
            "emoji" => {
                d.keys("i");
                d.paste(":mus");
            }
            "match" => {
                d.keys("/wide");
                d.code(K::Enter);
            }
            other => panic!("unknown resize state {other}"),
        }
        for width in 1..=100 {
            d.resize(width, 24);
        }
        for height in 1..=40 {
            d.resize(80, height);
        }
    }
    for width in [20, 40, 80] {
        let mut d = j.start(&format!("full draft rows {width}"), 0, false);
        d.begin();
        d.resize(width, 24);
        d.keys("i");
        for _ in 0..2 * width {
            d.code(K::Char('x'));
        }
    }
    let mut d = j.start("seen deadline", 0, false);
    d.begin();
    d.update(Update::Status(statuses(8)));
    d.msg("chief", row(1, 9));
    let tick = |d: &mut Driver, delta| {
        // Ordinary events advance by 17 ms. Land this tick exactly delta ms after the last frame.
        d.now = d.now + delta - 17;
        d.event(format!("tick exact +{delta}"), |a, now| a.tick(now));
    };
    let deadline = |d: &mut Driver| {
        // The first tick observes the newly drawn end and starts the watch.
        for delta in [0, 1999, 1, 1] {
            tick(d, delta);
        }
    };
    deadline(&mut d);
    d.update(Update::NotSeen(
        "chief".into(),
        "m1".into(),
        "refused".into(),
    ));
    deadline(&mut d);
    d.shown(false);
    d.msg("chief", row(2, 9));
    tick(&mut d, 3000);
    d.shown(true);
    deadline(&mut d);
}

#[test]
fn conversation_replay() {
    let Ok(mode) = std::env::var("ATM_CHAT_REPLAY") else {
        return;
    };
    let directory =
        PathBuf::from(std::env::var_os("ATM_CHAT_REPLAY_DIR").expect("set ATM_CHAT_REPLAY_DIR"));
    let path = Path::new(&directory).join("talk.replay");
    let tape = match mode.as_str() {
        "record" => {
            std::fs::create_dir_all(&directory).unwrap();
            Tape::Record(BufWriter::new(File::create(path).unwrap()))
        }
        "check" => Tape::Check(BufReader::new(File::open(path).unwrap())),
        _ => panic!("set ATM_CHAT_REPLAY to record or check"),
    };
    let mut j = Judge {
        tape,
        run: String::new(),
        runs: 0,
        step: 0,
        total: 0,
        event: String::new(),
        scratch: tempfile::tempdir().unwrap(),
    };
    draft_flow(&mut j.start("drafts", 0, false));
    reader_flow(&mut j.start("reader", 0, false));
    let vim = super::nvim::available();
    if vim {
        vim_flow(&mut j.start("vim", 0, true));
    }
    let keys = alphabet();
    for seed in [1, 11, 19, 41, 12345, 13337, 0xabad1dea, 0xcafef00d] {
        random_flow(&mut j.start("random", seed, false), Random(seed), &keys);
    }
    for mode in [
        "normal",
        "insert",
        "emoji",
        "jump",
        "search",
        "help",
        "command",
        "output",
        "pick",
        "choose",
        "naming",
        "name",
        "load",
        "confirm",
        "creating",
        "finishing",
        "quick",
        "finishing-quick",
        "recording",
        "transcribing",
        "prefix-d",
        "prefix-c",
        "count",
        "vim-i",
        "vim-normal",
        "vim-visual",
        "vim-replace",
        "vim-wait",
    ] {
        let use_vim = mode.starts_with("vim-");
        if use_vim && !vim {
            continue;
        }
        // The seed shuffles the full alphabet, without gambling that a rare key will be generated.
        let seed = 0x91b7;
        let mut rng = Random(seed);
        let mut shuffled = keys.clone();
        for i in (1..shuffled.len()).rev() {
            shuffled.swap(i, rng.n(i as u64 + 1));
        }
        for (i, k) in shuffled.into_iter().enumerate() {
            let mut d = j.start(&format!("keys {mode}/{i}"), seed, use_vim);
            enter_mode(&mut d, mode);
            d.key(k);
        }
    }
    boundary_sweep(&mut j);
    j.finish();
    REPLAY_NOW.set(None);
}
