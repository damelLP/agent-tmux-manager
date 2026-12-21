//! `/model` and `/effort` in the message box: a popup lists what the seat can be given, and the pick is saved to
//! the seat the popup was opened for. The list knows nothing of models: it shows rows and answers with one.

use super::feed::Update;
use super::picker;
use super::text::{fit, width};
use super::tmux::{Launch, Tmux};
use crate::client::{self, CallError};
use atm_core::id::SeatName;
use atm_core::limits::MAX_LINE;
use atm_protocol::{code, ChoiceKind, SeatChoice, SeatChoicesResult};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{DefaultTerminal, Frame};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

/// Each socket read or write of a request waits at most 10 s. It is no limit on the whole request.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// The most columns the popup asks for, its border included.
const MAX_COLUMNS: usize = 80;
pub(super) const NO_ANSWER: &str = "the picker gave no answer";

/// What a bare command in the message box sets on the seat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Model,
    Effort,
}

impl Setting {
    /// The setting a draft asks for: the bare command and nothing after it.
    pub fn of(draft: &str) -> Option<Self> {
        match draft.trim() {
            "/model" => Some(Self::Model),
            "/effort" => Some(Self::Effort),
            _ => None,
        }
    }

    fn kind(self) -> ChoiceKind {
        match self {
            Self::Model => ChoiceKind::Model,
            Self::Effort => ChoiceKind::Effort,
        }
    }

    /// The seat's field as `seat.update` names it; the footer's word for it and the in-session command too.
    pub fn field(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
        }
    }

    fn title(self, seat: &SeatName, harness: Option<&str>) -> String {
        let what = match self {
            Self::Model => "Model",
            Self::Effort => "Effort",
        };
        match harness {
            Some(harness) => format!("{what}: {seat} ({harness})"),
            None => format!("{what}: {seat}"),
        }
    }

    fn none_listed(self, seat: &SeatName, harness: Option<&str>) -> String {
        let what = match self {
            Self::Model => "models",
            Self::Effort => "effort levels",
        };
        let whose = harness.unwrap_or(seat.as_str());
        format!("no {what} are listed for {whose}")
    }
}

/// Lists the seat's choices, lets him pick one in a popup, saves it, and where the running agent takes the
/// command in its session, sends it that: all off the drawing thread. `harness` is what the seat's agent runs
/// on, where known: for the title and for saying that nothing is listed, when atmd does not name the seat's.
pub fn start(
    socket: PathBuf,
    tmux: Tmux,
    launch: Launch,
    seat: SeatName,
    setting: Setting,
    harness: Option<String>,
    tx: Sender<Update>,
) -> io::Result<()> {
    let folder = super::scratch::folder().map_err(io::Error::other)?;
    std::thread::Builder::new()
        .name("seat choices".into())
        .spawn(move || {
            let result = choose(
                &seat,
                setting,
                harness.as_deref(),
                |method, params| client::call(&socket, method, params, CALL_WAIT),
                |title, rows| popup(folder, &tmux, &launch, title, rows, size(title, rows)),
            );
            let _ = tx.send(Update::SeatChosen(result));
        })
        .map(drop)
}

/// What to say once the picker has closed: what was saved to `seat` and when it applies, nothing when the
/// popup closed with no change, or why not. Every request names `seat`, whatever the chat shows by then.
fn choose(
    seat: &SeatName,
    setting: Setting,
    harness: Option<&str>,
    mut call: impl FnMut(&'static str, serde_json::Value) -> Result<serde_json::Value, CallError>,
    popup: impl FnOnce(&str, &[SeatChoice]) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let refused = |e| refused(seat, e);
    let reply = call("seat.choices", json!({ "name": seat })).map_err(refused)?;
    let listed: SeatChoicesResult = serde_json::from_value(reply)
        .map_err(|e| format!("cannot read atmd's choices reply: {e}"))?;
    let (rows, live) = (listed.rows, listed.live);
    // The harness the rows were built for is the seat file's; an older atmd does not say, and the running
    // agent's is the nearest known.
    let harness = listed.harness.as_deref().or(harness);
    let rows: Vec<SeatChoice> = rows
        .into_iter()
        .filter(|row| row.kind == setting.kind())
        .collect();
    if rows.is_empty() {
        return Err(setting.none_listed(seat, harness));
    }
    let Some(name) = popup(&setting.title(seat, harness), &rows)? else {
        return Ok(None);
    };
    match rows.iter().find(|row| row.name == name) {
        // The rows are still in the file: tmux reports success without opening a popup over another one,
        // and a popup's program may end well without writing an answer.
        None => Err(NO_ANSWER.into()),
        Some(row) if row.current => Ok(None),
        // A name is one word: saved, it may be typed to the agent as a command, where anything after a space
        // or a control character would be text of its own.
        Some(_) if name.chars().any(|c| c.is_whitespace() || c.is_control()) => Err(format!(
            "{} name refused, it holds whitespace or a control character: {name:?}",
            setting.field()
        )),
        Some(_) => {
            call(
                "seat.update",
                json!({ "name": seat, (setting.field()): name }),
            )
            .map_err(refused)?;
            let what = format!("{seat} {} {name}", setting.field());
            if !live.contains(&setting.kind()) {
                return Ok(Some(format!("saved for next start: {what}")));
            }
            // The running agent takes the command in its session: the message that typing it sends, to the
            // picker's seat. It is no draft: the box and a send of its own in flight play no part.
            let command = format!("/{} {name}", setting.field());
            match call(
                "send",
                json!({ "to": seat, "body": command, "blocker": true }),
            ) {
                Ok(_) => Ok(Some(format!("saved, applies now: {what}"))),
                Err(e) => Err(format!("{e}; {what} is saved for next start")),
            }
        }
    }
}

/// Why atmd refused a request about `seat`, in the footer's words.
pub(super) fn refused(seat: &SeatName, e: CallError) -> String {
    match e {
        CallError::Daemon(e) if e.code == code::NOT_FOUND => format!("no seat for {seat}"),
        e => e.to_string(),
    }
}

/// Shows what is `offered` in a tmux popup of `size` cells. None when he closed the popup with no answer.
pub(super) fn popup<T: Serialize + ?Sized>(
    folder: &Path,
    tmux: &Tmux,
    launch: &Launch,
    title: &str,
    offered: &T,
    size: (u16, u16),
) -> Result<Option<String>, String> {
    in_file(folder, offered, |file| {
        let command = launch.command(&["chat", "choose", file]);
        tmux.popup(title, &command, Some(size))
    })
}

/// Hands what is `offered` to the popup's program, which `show` runs with the name of a private file it is
/// in, and returns the answer it left there: the picked row's name or the rows he ticked, or nothing when he
/// closed the popup without one. A program that ended badly gave no answer: it was closed by no key of his.
/// The answer is read through the descriptor the offer was written with, whatever the path names by then; it
/// names rows that were offered, so one longer than the offer is none.
fn in_file<T: Serialize + ?Sized>(
    folder: &Path,
    offered: &T,
    show: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<Option<String>, String> {
    let scratch = |e: io::Error| format!("cannot use picker file: {e}");
    let private = tempfile::Builder::new()
        .prefix("atm-seat-choices-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(folder)
        .map_err(scratch)?;
    let mut file = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&private)
        .map_err(scratch)?;
    let offered = serde_json::to_vec(offered).map_err(|e| scratch(e.into()))?;
    file.write_all(&offered).map_err(scratch)?;
    let path = std::path::absolute(file.path()).map_err(scratch)?;
    let name = path.to_str().ok_or("picker file path is not UTF-8")?;
    if !show(name)? {
        return Err(NO_ANSWER.into());
    }
    let file = file.as_file_mut();
    let mut answer = Vec::new();
    let read = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.take(offered.len() as u64 + 1).read_to_end(&mut answer));
    match (read, String::from_utf8(answer)) {
        (Ok(_), Ok(answer)) if answer.len() <= offered.len() => {
            Ok(Some(answer).filter(|answer| !answer.is_empty()))
        }
        _ => Err(NO_ANSWER.into()),
    }
}

/// The popup's size in cells for `rows` under `title`, its border included. tmux clamps it to the client.
fn size(title: &str, rows: &[SeatChoice]) -> (u16, u16) {
    let names = names_width(rows);
    let widest = rows
        .iter()
        .map(|row| {
            let (name, description) = parts(row, names);
            width(&name) + width(&description) + 1
        })
        .max()
        .unwrap_or(0);
    // tmux keeps two cells of border on each side of the title and its two spaces, or cuts the title short.
    let columns = (widest.max(width(title) + 4) + 2).min(MAX_COLUMNS);
    let cells = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    (cells(columns), cells(rows.len() + 2))
}

fn names_width(rows: &[SeatChoice]) -> usize {
    rows.iter()
        .map(|row| width(&fit(&row.name, usize::MAX)))
        .max()
        .unwrap_or(0)
}

/// A row's text in two parts: its mark and its name, padded to `names` columns; then its description.
fn parts(row: &SeatChoice, names: usize) -> (String, String) {
    let mark = if row.current { '✓' } else { ' ' };
    let name = fit(&row.name, usize::MAX);
    let pad = " ".repeat(names.saturating_sub(width(&name)));
    let description = match fit(&row.description, usize::MAX) {
        text if text.is_empty() => text,
        text => format!("  {text}"),
    };
    (format!(" {mark} {name}{pad}"), description)
}

/// What the hidden command finds in its file: rows to pick one of, or the skills and MCP servers to tick.
#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(untagged)]
enum Offered {
    Rows(Vec<SeatChoice>),
    Ticks(picker::Offer),
}

/// The hidden `atm chat choose` command: shows what `file` offers and replaces it with the answer: the picked
/// row's name or the rows he ticked and unticked, or nothing when he closes the list without one. It fails
/// only when it could not do that.
pub fn run(file: &Path) -> io::Result<()> {
    let (mut file, offered) = open(file)?;
    let offered: Offered = serde_json::from_slice(&offered)?;
    let mut term = ratatui::try_init()?;
    let answer = match offered {
        Offered::Rows(rows) => pick(&mut term, List::new(rows)),
        Offered::Ticks(offer) => picker::pick(&mut term, offer),
    };
    let _ = ratatui::try_restore();
    hand_back(&mut file, answer?.as_deref().unwrap_or_default())
}

/// Opens the popup's file, once, and reads what it offers. Only a regular file that is no link is read, and
/// the answer goes back through the same descriptor: nothing is opened or cut short by its path again. The
/// open never makes the file this program's terminal. What is offered came from atmd in one wire line: a
/// longer file is refused, and no more of it than that is read.
fn open(path: &Path) -> io::Result<(File, Vec<u8>)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("the picker's file is not a regular file"));
    }
    let mut offered = Vec::new();
    let limit = u64::try_from(MAX_LINE).unwrap_or(u64::MAX);
    Read::by_ref(&mut file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut offered)?;
    if offered.len() > MAX_LINE {
        return Err(io::Error::other(
            "the picker's file is longer than a wire line",
        ));
    }
    Ok((file, offered))
}

/// Replaces what `file` offered with `answer`.
fn hand_back(file: &mut File, answer: &str) -> io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(answer.as_bytes())
}

fn pick(term: &mut DefaultTerminal, mut list: List) -> io::Result<Option<String>> {
    loop {
        term.draw(|frame| list.draw(frame))?;
        match list.input(event::read()?) {
            Input::Continue => (),
            Input::Cancel => return Ok(None),
            Input::Accept(name) => return Ok(Some(name)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Continue,
    Cancel,
    Accept(String),
}

/// The rows, the one the keys are on, and the first one in view.
struct List {
    rows: Vec<SeatChoice>,
    at: usize,
    top: usize,
}

impl List {
    /// Opens on the first current row.
    fn new(rows: Vec<SeatChoice>) -> Self {
        let at = rows.iter().position(|row| row.current).unwrap_or(0);
        Self { rows, at, top: 0 }
    }

    fn input(&mut self, event: Event) -> Input {
        let Event::Key(key) = event else {
            return Input::Continue;
        };
        if key.kind == KeyEventKind::Release {
            return Input::Continue;
        }
        let modified = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return Input::Cancel,
            _ if modified => (),
            KeyCode::Char('q') => return Input::Cancel,
            KeyCode::Enter => {
                return match self.rows.get(self.at) {
                    Some(row) => Input::Accept(row.name.clone()),
                    None => Input::Cancel,
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.at = (self.at + 1).min(self.rows.len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => self.at = self.at.saturating_sub(1),
            _ => (),
        }
        Input::Continue
    }

    /// One row for each choice, in the terminal's own look: the row the keys are on reversed, descriptions dim.
    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let (columns, height) = (usize::from(area.width), usize::from(area.height));
        // As much of the list as fits, with the row the keys are on in view.
        self.top = self.top.min(self.rows.len().saturating_sub(height));
        if self.at < self.top {
            self.top = self.at;
        } else if self.at >= self.top + height {
            self.top = (self.at + 1).saturating_sub(height);
        }
        let names = names_width(&self.rows);
        let lines: Vec<Line> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.top)
            .take(height)
            .map(|(i, row)| {
                let (plain, dim) = if i == self.at {
                    let reversed = Style::new().add_modifier(Modifier::REVERSED);
                    (reversed.add_modifier(Modifier::BOLD), reversed)
                } else {
                    (Style::new(), Style::new().add_modifier(Modifier::DIM))
                };
                let (name, description) = parts(row, names);
                let name = fit(&name, columns);
                let description = fit(&description, columns.saturating_sub(width(&name)));
                let rest = columns.saturating_sub(width(&name) + width(&description));
                Line::from(vec![
                    Span::styled(name, plain),
                    Span::styled(description, dim),
                    Span::styled(" ".repeat(rest), dim),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_protocol::{ChoiceSource, SeatUpdateParams, SendParams, WireError};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::KeyEvent;
    use ratatui::style::Color;
    use ratatui::Terminal;
    use std::cell::RefCell;

    type Calls = RefCell<Vec<(&'static str, serde_json::Value)>>;

    fn row(kind: ChoiceKind, name: &str, description: &str, current: bool) -> SeatChoice {
        SeatChoice {
            kind,
            name: name.into(),
            description: description.into(),
            source: ChoiceSource::Harness,
            current,
        }
    }

    /// What a Claude seat is offered: Opus is its model and high its effort.
    fn offered() -> Vec<SeatChoice> {
        vec![
            row(
                ChoiceKind::Skill,
                "code-review",
                "Review pull requests",
                true,
            ),
            row(ChoiceKind::Model, "claude-opus-5-5", "Opus", true),
            row(ChoiceKind::Model, "claude-fable-5-2", "Fable", false),
            row(ChoiceKind::Model, "claude-spark-5-1", "Spark", false),
            row(ChoiceKind::Mcp, "pull-requests", "example-pr-index", true),
            row(
                ChoiceKind::Effort,
                "low",
                "Fastest, minimal reasoning",
                false,
            ),
            row(ChoiceKind::Effort, "high", "Deep reasoning", true),
        ]
    }

    fn of_kind(kind: ChoiceKind) -> Vec<SeatChoice> {
        offered().into_iter().filter(|r| r.kind == kind).collect()
    }

    fn seat() -> SeatName {
        "reviewer".parse().unwrap()
    }

    /// A daemon that lists `rows` with these `live` kinds (left out of its reply when there are none, as an
    /// older atmd leaves them out) and no harness, and refuses one method in these words if any.
    fn daemon<'a>(
        calls: &'a Calls,
        rows: &'a [SeatChoice],
        live: &'a [ChoiceKind],
        refusal: Option<(&'a str, &'a str)>,
    ) -> impl FnMut(&'static str, serde_json::Value) -> Result<serde_json::Value, CallError> + 'a
    {
        move |method, params| {
            calls.borrow_mut().push((method, params));
            match refusal {
                Some((refused, why)) if refused == method => {
                    Err(CallError::Daemon(WireError::new(code::INVALID_PARAMS, why)))
                }
                _ if method == "seat.choices" => Ok(json!(SeatChoicesResult {
                    rows: rows.to_vec(),
                    live: live.to_vec(),
                    ..Default::default()
                })),
                _ => Ok(json!({})),
            }
        }
    }

    fn no_popup(_: &str, _: &[SeatChoice]) -> Result<Option<String>, String> {
        panic!("the popup opened")
    }

    #[test]
    fn only_the_bare_commands_ask_for_a_picker() {
        for (draft, setting) in [
            ("/model", Some(Setting::Model)),
            ("  /effort \n", Some(Setting::Effort)),
            ("/model opus", None),
            ("/modelx", None),
            ("/clear", None),
            ("/model\nand a second line", None),
            ("see /model", None),
            ("", None),
        ] {
            assert_eq!(Setting::of(draft), setting, "{draft:?}");
        }
    }

    #[test]
    fn a_pick_saves_that_one_field_on_the_seat_the_popup_was_opened_for() {
        for (setting, kind, pick, title, update, said) in [
            (
                Setting::Model,
                ChoiceKind::Model,
                "claude-fable-5-2",
                "Model: reviewer (claude)",
                json!({ "name": "reviewer", "model": "claude-fable-5-2" }),
                "saved for next start: reviewer model claude-fable-5-2",
            ),
            (
                Setting::Effort,
                ChoiceKind::Effort,
                "low",
                "Effort: reviewer (claude)",
                json!({ "name": "reviewer", "effort": "low" }),
                "saved for next start: reviewer effort low",
            ),
        ] {
            let (calls, rows) = (Calls::default(), offered());
            let saved = choose(
                &seat(),
                setting,
                Some("claude"),
                daemon(&calls, &rows, &[], None),
                |shown, listed| {
                    assert_eq!(shown, title);
                    assert_eq!(listed, of_kind(kind));
                    Ok(Some(pick.to_owned()))
                },
            );
            // Nothing is live (an older atmd says nothing of it): the seat is saved and no command is sent.
            assert_eq!(saved, Ok(Some(said.to_owned())));
            assert_eq!(
                *calls.borrow(),
                [
                    ("seat.choices", json!({ "name": "reviewer" })),
                    ("seat.update", update.clone()),
                ]
            );
            // The daemon reads it as a patch of that field alone.
            let patch: SeatUpdateParams = serde_json::from_value(update).unwrap();
            let (model, effort) = match setting {
                Setting::Model => (Some(Some(pick.to_owned())), None),
                Setting::Effort => (None, Some(pick.to_owned())),
            };
            assert_eq!((patch.model, patch.effort), (model, effort));
            assert!(patch.harness.is_none() && patch.skills.is_none() && patch.mcps.is_none());
        }
    }

    #[test]
    fn a_live_kind_is_saved_and_then_applied_at_once_by_the_command_typing_it_sends() {
        let both = [ChoiceKind::Model, ChoiceKind::Effort];
        for (setting, pick, body, said) in [
            (
                Setting::Model,
                "claude-fable-5-2",
                "/model claude-fable-5-2",
                "saved, applies now: reviewer model claude-fable-5-2",
            ),
            (
                Setting::Effort,
                "low",
                "/effort low",
                "saved, applies now: reviewer effort low",
            ),
        ] {
            let (calls, rows) = (Calls::default(), offered());
            let saved = choose(
                &seat(),
                setting,
                Some("claude"),
                daemon(&calls, &rows, &both, None),
                |_, _| Ok(Some(pick.to_owned())),
            );
            assert_eq!(saved, Ok(Some(said.to_owned())));
            let calls = calls.borrow();
            let methods: Vec<&str> = calls.iter().map(|(method, _)| *method).collect();
            assert_eq!(methods, ["seat.choices", "seat.update", "send"]);
            // To the picker's seat, urgent as a typed Enter is, answering nothing and not held.
            let command = &calls[2].1;
            assert_eq!(
                *command,
                json!({ "to": "reviewer", "body": body, "blocker": true })
            );
            let sent: SendParams = serde_json::from_value(command.clone()).unwrap();
            assert_eq!(
                (sent.reply_to, sent.edits, sent.wait, sent.fyi),
                (None, None, false, false)
            );
            assert_eq!(atm_core::message::slash_line(&sent.body), Some(body));
        }
        // Only the kind picked counts.
        let (calls, rows) = (Calls::default(), offered());
        let saved = choose(
            &seat(),
            Setting::Model,
            Some("claude"),
            daemon(&calls, &rows, &[ChoiceKind::Effort], None),
            |_, _| Ok(Some("claude-fable-5-2".into())),
        );
        assert_eq!(
            saved,
            Ok(Some(
                "saved for next start: reviewer model claude-fable-5-2".into()
            ))
        );
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn a_refused_save_sends_nothing_and_a_refused_command_leaves_the_seat_saved() {
        let both = [ChoiceKind::Model, ChoiceKind::Effort];
        let (calls, rows) = (Calls::default(), offered());
        let why = "invalid seat config: claude has no model 'claude-spark-5-1'";
        let saved = choose(
            &seat(),
            Setting::Model,
            Some("claude"),
            daemon(&calls, &rows, &both, Some(("seat.update", why))),
            |_, _| Ok(Some("claude-spark-5-1".into())),
        );
        assert_eq!(saved, Err(why.into()));
        assert_eq!(calls.borrow().len(), 2, "no command after a refused save");

        let calls = Calls::default();
        let saved = choose(
            &seat(),
            Setting::Model,
            Some("claude"),
            daemon(
                &calls,
                &rows,
                &both,
                Some(("send", "reviewer is not running")),
            ),
            |_, _| Ok(Some("claude-fable-5-2".into())),
        );
        assert_eq!(
            saved,
            Err(
                "reviewer is not running; reviewer model claude-fable-5-2 is saved for next start"
                    .into()
            )
        );
        assert_eq!(calls.borrow().len(), 3);
    }

    #[test]
    fn a_name_with_whitespace_or_a_control_character_is_refused_and_reaches_no_one() {
        for name in [
            "claude fable",
            "opus\n/clear",
            "opus\t",
            "opus\u{1b}[31m",
            "opus\u{a0}5",
        ] {
            let rows = [
                row(ChoiceKind::Model, "claude-opus-5-5", "Opus", true),
                row(ChoiceKind::Model, name, "", false),
            ];
            // Whether the running agent would take the command or not: neither saved nor sent.
            for live in [&[ChoiceKind::Model][..], &[]] {
                let calls = Calls::default();
                let saved = choose(
                    &seat(),
                    Setting::Model,
                    Some("claude"),
                    daemon(&calls, &rows, live, None),
                    |_, _| Ok(Some(name.to_owned())),
                );
                let why = "model name refused, it holds whitespace or a control character";
                assert_eq!(saved, Err(format!("{why}: {name:?}")));
                assert_eq!(calls.borrow().len(), 1, "{name:?}");
            }
        }
    }

    #[test]
    fn the_current_row_a_closed_popup_and_no_answer_make_no_request() {
        let rows = offered();
        for (answer, outcome) in [
            (Some("claude-opus-5-5"), Ok(None)),
            (None, Ok(None)),
            // tmux did not open the popup: the file still holds the rows.
            (Some(r#"[{"kind":"model"}]"#), Err(NO_ANSWER.to_owned())),
        ] {
            let calls = Calls::default();
            let saved = choose(
                &seat(),
                Setting::Model,
                Some("claude"),
                daemon(&calls, &rows, &[], None),
                |_, _| Ok(answer.map(str::to_owned)),
            );
            assert_eq!(saved, outcome, "{answer:?}");
            assert_eq!(calls.borrow().len(), 1, "{answer:?}");
        }
        // A popup that could not open says why, and nothing is saved.
        let calls = Calls::default();
        let saved = choose(
            &seat(),
            Setting::Model,
            None,
            daemon(&calls, &rows, &[], None),
            |title, _| {
                assert_eq!(title, "Model: reviewer");
                Err("no tmux client for popup".into())
            },
        );
        assert_eq!(saved, Err("no tmux client for popup".into()));
        assert_eq!(calls.borrow().len(), 1);
    }

    #[test]
    fn no_rows_or_no_seat_say_so_without_a_popup() {
        let skills = of_kind(ChoiceKind::Skill);
        for (setting, harness, said) in [
            (
                Setting::Model,
                Some("codex"),
                "no models are listed for codex",
            ),
            (
                Setting::Effort,
                Some("codex"),
                "no effort levels are listed for codex",
            ),
            (Setting::Model, None, "no models are listed for reviewer"),
        ] {
            let calls = Calls::default();
            let saved = choose(
                &seat(),
                setting,
                harness,
                daemon(&calls, &skills, &[], None),
                no_popup,
            );
            assert_eq!(saved, Err(said.into()));
            assert_eq!(calls.borrow().len(), 1);
        }
        for (code, why, said) in [
            (
                code::NOT_FOUND,
                "seat 'reviewer' not found",
                "no seat for reviewer",
            ),
            (
                code::UNKNOWN_METHOD,
                "unknown method seat.choices",
                "unknown method seat.choices",
            ),
        ] {
            let saved = choose(
                &seat(),
                Setting::Model,
                Some("claude"),
                |_, _| Err(CallError::Daemon(WireError::new(code, why))),
                no_popup,
            );
            assert_eq!(saved, Err(said.into()));
        }
    }

    #[test]
    fn the_title_and_the_no_rows_words_name_the_seats_harness_from_the_reply() {
        // The seat file says pi; the agent still running was started on claude.
        let reply = |rows: Vec<SeatChoice>| {
            move |_: &'static str, _: serde_json::Value| {
                Ok(json!({ "harness": "pi", "rows": rows }))
            }
        };
        let closed = choose(
            &seat(),
            Setting::Model,
            Some("claude"),
            reply(of_kind(ChoiceKind::Model)),
            |title, _| {
                assert_eq!(title, "Model: reviewer (pi)");
                Ok(None)
            },
        );
        assert_eq!(closed, Ok(None));
        let none = choose(
            &seat(),
            Setting::Effort,
            Some("claude"),
            reply(of_kind(ChoiceKind::Model)),
            no_popup,
        );
        assert_eq!(none, Err("no effort levels are listed for pi".into()));
    }

    /// The popup's program as `in_file` runs it: reads the rows from the file named and answers through it.
    fn program(answer: &'static str) -> impl FnOnce(&str) -> Result<bool, String> {
        move |path| {
            let (mut file, offered) = open(Path::new(path)).unwrap();
            let rows: Vec<SeatChoice> = serde_json::from_slice(&offered).unwrap();
            assert_eq!(rows, of_kind(ChoiceKind::Model));
            hand_back(&mut file, answer).unwrap();
            Ok(true)
        }
    }

    #[test]
    fn the_rows_go_out_and_the_answer_comes_back_in_one_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let rows = of_kind(ChoiceKind::Model);
        let answer = in_file(dir.path(), &rows, |path| {
            let file = Path::new(path);
            assert!(file.is_absolute());
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(file), mode(file.parent().unwrap())), (0o600, 0o700));
            program("claude-fable-5-2")(path)
        });
        // The name alone: nothing of the longer rows is left behind it.
        assert_eq!(answer, Ok(Some("claude-fable-5-2".into())));
        let no_client = "no tmux client for popup".to_owned();
        assert_eq!(
            in_file(dir.path(), &rows, |_| Err(no_client.clone())),
            Err(no_client)
        );
    }

    #[test]
    fn a_closed_popup_answers_with_nothing_and_a_program_that_failed_gave_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let rows = of_kind(ChoiceKind::Model);
        // Esc or q: the program empties the file and ends well.
        assert_eq!(in_file(dir.path(), &rows, program("")), Ok(None));
        // It could not be run, or could not start its terminal or read its rows: it ended badly.
        assert_eq!(
            in_file(dir.path(), &rows, |_| Ok(false)),
            Err(NO_ANSWER.into())
        );
    }

    #[test]
    fn the_answer_is_read_from_the_file_the_rows_went_to_and_is_no_longer_than_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let rows = of_kind(ChoiceKind::Model);
        let offered = serde_json::to_string(&rows).unwrap();
        // The path names a link to another file by now: what is read is still the file the rows were written
        // to. It holds the rows, which name no row.
        let elsewhere = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(elsewhere.path(), "claude-spark-5-1").unwrap();
        let answer = in_file(dir.path(), &rows, |path| {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), path).unwrap();
            Ok(true)
        });
        assert_eq!(answer, Ok(Some(offered.clone())));
        // An answer is one row's name: more than was offered, or no text, is no answer.
        for bad in [vec![b'x'; offered.len() + 1], vec![0xff, 0xfe]] {
            let answer = in_file(dir.path(), &rows, |path| {
                std::fs::write(path, &bad).unwrap();
                Ok(true)
            });
            assert_eq!(answer, Err(NO_ANSWER.into()));
        }
        let answer = in_file(dir.path(), &rows, |path| {
            std::fs::write(path, "y".repeat(offered.len())).unwrap();
            Ok(true)
        });
        assert_eq!(answer, Ok(Some("y".repeat(offered.len()))));
    }

    #[test]
    fn the_popups_program_opens_its_file_once_and_only_a_regular_file_that_is_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let rows = dir.path().join("rows");
        std::fs::write(&rows, "[]").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&rows, &link).unwrap();
        assert!(open(&link).is_err());
        // Not a regular file: refused before anything is read from it or cut short.
        assert!(open(Path::new("/dev/null")).is_err());
        assert!(open(dir.path()).is_err());
        assert!(open(&dir.path().join("missing")).is_err());
        assert_eq!(std::fs::read_to_string(&rows).unwrap(), "[]");

        // The answer goes to the file the rows were read from, though the path names another by now.
        std::fs::write(&rows, "the rows, longer than the answer").unwrap();
        let (mut file, read) = open(&rows).unwrap();
        assert_eq!(read, b"the rows, longer than the answer");
        let moved = dir.path().join("moved");
        std::fs::rename(&rows, &moved).unwrap();
        std::fs::write(&rows, "another file").unwrap();
        hand_back(&mut file, "low").unwrap();
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "low");
        assert_eq!(std::fs::read_to_string(&rows).unwrap(), "another file");
    }

    #[test]
    fn the_popups_program_reads_no_more_than_a_wire_line_from_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let rows = dir.path().join("rows");
        std::fs::write(&rows, vec![b' '; MAX_LINE]).unwrap();
        let (_, read) = open(&rows).unwrap();
        assert_eq!(read.len(), MAX_LINE);

        // One byte more than atmd could have sent: the program fails, and the file is as it was.
        std::fs::write(&rows, vec![b' '; MAX_LINE + 1]).unwrap();
        let refused = open(&rows).map(|_| ()).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the picker's file is longer than a wire line"
        );
        assert_eq!(std::fs::metadata(&rows).unwrap().len(), MAX_LINE as u64 + 1);
    }

    #[test]
    fn the_hidden_command_tells_rows_to_pick_from_skills_and_mcp_servers_to_tick() {
        let rows = of_kind(ChoiceKind::Model);
        let one = serde_json::to_vec(&rows).unwrap();
        assert_eq!(
            serde_json::from_slice::<Offered>(&one).unwrap(),
            Offered::Rows(rows)
        );
        let ticks = json!({ "harness": "claude", "rows": of_kind(ChoiceKind::Skill) });
        let offered: Offered = serde_json::from_value(ticks.clone()).unwrap();
        let Offered::Ticks(offer) = offered else {
            panic!("not the picker's offer")
        };
        assert_eq!(json!(offer), ticks);
        // Anything else is neither, and nothing is shown.
        for other in ["{}", "[1]", "\"claude-opus-5-5\"", ""] {
            assert!(serde_json::from_str::<Offered>(other).is_err(), "{other}");
        }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn drawn(list: &mut List, columns: u16, rows: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        terminal.draw(|frame| list.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn line(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    /// The text of the one row drawn reversed.
    fn selected(buffer: &Buffer) -> String {
        let reversed = |y: u16| buffer[(0, y)].modifier.contains(Modifier::REVERSED);
        let rows: Vec<u16> = (0..buffer.area.height).filter(|y| reversed(*y)).collect();
        assert_eq!(rows.len(), 1, "one selected row");
        line(buffer, rows[0])
    }

    #[test]
    fn the_list_opens_on_the_current_row_and_marks_it_in_the_terminals_own_look() {
        let mut rows = of_kind(ChoiceKind::Model);
        rows.swap(0, 1);
        let mut list = List::new(rows);
        let frame = drawn(&mut list, 30, 3);
        assert_eq!(line(&frame, 0), "   claude-fable-5-2  Fable    ");
        assert_eq!(line(&frame, 1), " ✓ claude-opus-5-5   Opus     ");
        assert_eq!(line(&frame, 2), "   claude-spark-5-1  Spark    ");
        assert_eq!(selected(&frame), line(&frame, 1));
        for y in 0..3 {
            for x in 0..30 {
                let cell = &frame[(x, y)];
                assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
                // The whole selected row is reversed and its name bold; elsewhere only descriptions are dim.
                let name = x < 19;
                assert_eq!(cell.modifier.contains(Modifier::REVERSED), y == 1);
                assert_eq!(cell.modifier.contains(Modifier::BOLD), y == 1 && name);
                assert_eq!(cell.modifier.contains(Modifier::DIM), y != 1 && !name);
            }
        }
    }

    #[test]
    fn j_k_and_the_arrows_move_enter_picks_and_esc_or_q_close() {
        let mut list = List::new(of_kind(ChoiceKind::Model));
        assert_eq!(list.at, 0);
        for (code, at) in [
            (KeyCode::Char('k'), 0),
            (KeyCode::Char('j'), 1),
            (KeyCode::Down, 2),
            (KeyCode::Char('j'), 2),
            (KeyCode::Up, 1),
            (KeyCode::Char('x'), 1),
        ] {
            assert_eq!(list.input(key(code)), Input::Continue);
            assert_eq!(list.at, at, "{code:?}");
        }
        let ctrl_j = Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(list.input(ctrl_j), Input::Continue);
        assert_eq!(list.input(Event::Paste("jj".into())), Input::Continue);
        assert_eq!(list.at, 1);
        assert_eq!(
            list.input(key(KeyCode::Enter)),
            Input::Accept("claude-fable-5-2".into())
        );
        assert_eq!(list.input(key(KeyCode::Esc)), Input::Cancel);
        assert_eq!(list.input(key(KeyCode::Char('q'))), Input::Cancel);
        // The list answers with the row itself; whether that changes anything is not the list's to say.
        list.at = 0;
        assert_eq!(
            list.input(key(KeyCode::Enter)),
            Input::Accept("claude-opus-5-5".into())
        );
        assert_eq!(
            List::new(Vec::new()).input(key(KeyCode::Enter)),
            Input::Cancel
        );
    }

    #[test]
    fn a_list_longer_than_the_popup_scrolls_with_the_selection() {
        let rows = (0..10)
            .map(|i| row(ChoiceKind::Effort, &format!("level-{i}"), "", i == 7))
            .collect();
        let mut list = List::new(rows);
        let frame = drawn(&mut list, 20, 4);
        assert!(selected(&frame).starts_with(" ✓ level-7"));
        assert!(line(&frame, 0).contains("level-4") && line(&frame, 3).contains("level-7"));
        for _ in 0..5 {
            list.input(key(KeyCode::Char('k')));
        }
        let frame = drawn(&mut list, 20, 4);
        assert!(selected(&frame).contains("level-2"));
        assert_eq!(selected(&frame), line(&frame, 0));
        for _ in 0..9 {
            list.input(key(KeyCode::Down));
        }
        let frame = drawn(&mut list, 20, 4);
        assert!(selected(&frame).contains("level-9"));
        assert_eq!(selected(&frame), line(&frame, 3));
        // A taller popup shows all of it again.
        let frame = drawn(&mut list, 20, 12);
        assert!(line(&frame, 0).contains("level-0") && selected(&frame).contains("level-9"));
        // No rows, or no room: nothing to draw, and nothing breaks.
        drawn(&mut list, 20, 0);
        drawn(&mut List::new(Vec::new()), 20, 4);
    }

    #[test]
    fn a_narrow_popup_cuts_the_description_first_and_then_the_name() {
        let mut list = List::new(of_kind(ChoiceKind::Model));
        let frame = drawn(&mut list, 23, 3);
        assert_eq!(line(&frame, 0), " ✓ claude-opus-5-5   O…");
        assert_eq!(line(&frame, 1), "   claude-fable-5-2  F…");
        let frame = drawn(&mut list, 12, 3);
        assert_eq!(line(&frame, 0), " ✓ claude-o…");
        assert_eq!(selected(&frame), line(&frame, 0));
        drawn(&mut list, 0, 3);
    }

    #[test]
    fn the_popup_is_sized_for_its_rows_and_its_title() {
        let models = of_kind(ChoiceKind::Model);
        // " ✓ claude-fable-5-2  Fable " and the border: 29. The title needs one more: "┌─ " and " ─┐" around it.
        assert_eq!(size("Model: reviewer (claude)", &models), (30, 5));
        assert_eq!(size("Model", &models), (29, 5));
        let efforts = [row(ChoiceKind::Effort, "low", "", false)];
        assert_eq!(size("Effort: reviewer (claude)", &efforts), (31, 3));
        let long = [row(ChoiceKind::Model, "m", &"word ".repeat(40), false)];
        assert_eq!(size("Model: reviewer", &long), (80, 3));
    }
}
