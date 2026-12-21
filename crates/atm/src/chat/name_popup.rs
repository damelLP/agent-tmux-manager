//! The name-only popup for `o` and `O`. It shares the same seat-name rules as the footer fallback.

use super::app::{prompt, DIM, RED};
use super::feed::Update;
use super::text::{fit, width};
use super::tmux::{Launch, Tmux};
use atm_core::id::SeatName;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::text::{Line, Span};
use ratatui::{DefaultTerminal, Frame};
use std::fs::{OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::mpsc::Sender;

pub fn start(
    tmux: Tmux,
    launch: Launch,
    request: u64,
    title: String,
    tx: Sender<Update>,
) -> io::Result<()> {
    let folder = super::scratch::folder().map_err(io::Error::other)?;
    std::thread::Builder::new()
        .name("seat name popup".into())
        .spawn(move || {
            let _ = tx.send(Update::SeatNamed(
                request,
                open(folder, &tmux, &launch, &title),
            ));
        })
        .map(drop)
}

fn open(
    folder: &Path,
    tmux: &Tmux,
    launch: &Launch,
    title: &str,
) -> Result<Option<SeatName>, String> {
    let scratch_error = |e: io::Error| format!("cannot use name result file: {e}");
    let private = tempfile::Builder::new()
        .prefix("atm-seat-name-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(folder)
        .map_err(scratch_error)?;
    let mut result = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(&private)
        .map_err(scratch_error)?;
    let path = std::path::absolute(result.path()).map_err(scratch_error)?;
    let name_file = path.to_str().ok_or("name result path is not UTF-8")?;
    let command = launch.command(&["chat", "name-seat", name_file]);
    if !tmux.popup(title, &command, Some((64, 5)))? {
        return Ok(None);
    }
    let mut name = String::new();
    result.read_to_string(&mut name).map_err(scratch_error)?;
    name.parse()
        .map(Some)
        .map_err(|e| format!("invalid popup result: {e}"))
}

/// The hidden `atm chat name-seat` command. Success means a validated name was written.
pub fn run(result: &Path) -> io::Result<bool> {
    let mut term = ratatui::try_init()?;
    let answer = execute!(io::stdout(), EnableBracketedPaste).and_then(|()| read_name(&mut term));
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    let _ = ratatui::try_restore();
    let Some(name) = answer? else {
        return Ok(false);
    };
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(result)?
        .write_all(name.as_str().as_bytes())?;
    Ok(true)
}

fn read_name(term: &mut DefaultTerminal) -> io::Result<Option<SeatName>> {
    let mut state = NamePrompt::default();
    loop {
        term.draw(|frame| state.draw(frame))?;
        match state.input(event::read()?) {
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
    Accept(SeatName),
}

#[derive(Default)]
struct NamePrompt {
    text: String,
    invalid: bool,
}

impl NamePrompt {
    fn input(&mut self, event: Event) -> Input {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let modified = key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => return Input::Cancel,
                    KeyCode::Enter if !modified => {
                        let name = self.text.trim();
                        if name.is_empty() {
                            return Input::Cancel;
                        }
                        if let Ok(name) = name.parse() {
                            return Input::Accept(name);
                        }
                        self.invalid = true;
                    }
                    KeyCode::Backspace if !modified => {
                        self.text.pop();
                        self.invalid = false;
                    }
                    KeyCode::Char(ch) if !modified => {
                        self.text.push(ch);
                        self.invalid = false;
                    }
                    _ => (),
                }
            }
            Event::Paste(text) => {
                self.text.push_str(&text.replace(['\n', '\r'], " "));
                self.invalid = false;
            }
            _ => (),
        }
        Input::Continue
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let cols = usize::from(area.width);
        let label = fit("name: ", cols.saturating_sub(1));
        let entry = prompt("", &self.text, cols.saturating_sub(width(&label)));
        let cursor = width(&label) + entry.width();
        let help = "letters, digits, . _ -  ·  Enter next  ·  Esc cancels";
        let compact = "A–Z/a–z/0–9/._- · Enter next · Esc cancels";
        let help = if width(help) <= cols { help } else { compact };
        let hint = Line::styled(
            fit(invalid_seat_name_hint(&self.text).trim_start(), cols),
            RED,
        );
        let second = if self.invalid && area.height < 3 {
            hint.clone()
        } else {
            Line::styled(fit(help, cols), DIM)
        };
        let mut lines = vec![Line::from(vec![Span::styled(label, DIM), entry]), second];
        if self.invalid && area.height >= 3 {
            lines.push(hint);
        }
        frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
        if area.width > 0 && area.height > 0 {
            frame.set_cursor_position((cursor as u16, 0));
        }
    }
}

/// Give the shortest relevant rule after `SeatName` has refused the input.
pub(super) fn invalid_seat_name_hint(text: &str) -> &'static str {
    let name = text.trim();
    if !name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
    {
        "  start with A–Z/a–z/0–9"
    } else if name.is_ascii() && name.len() > 64 {
        "  at most 64 characters"
    } else {
        "  use A–Z, a–z, 0–9, ._-"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use event::KeyEvent;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn a_pasted_name_is_trimmed_on_enter() {
        let mut state = NamePrompt::default();
        assert_eq!(
            state.input(Event::Paste("\rnew-agent\n".into())),
            Input::Continue
        );
        assert_eq!(state.text, " new-agent ");
        assert_eq!(
            state.input(key(KeyCode::Enter)),
            Input::Accept("new-agent".parse().unwrap())
        );
    }

    #[test]
    fn invalid_name_stays_editable_and_the_next_edit_clears_the_hint() {
        let mut state = NamePrompt::default();
        state.input(Event::Paste("new\n".into()));
        state.input(key(KeyCode::Char('!')));
        assert_eq!(state.input(key(KeyCode::Enter)), Input::Continue);
        assert!(state.invalid);
        assert_eq!(state.text, "new !");
        state.input(key(KeyCode::Backspace));
        assert!(!state.invalid);
        state.input(key(KeyCode::Backspace));
        state.input(Event::Paste("-agent".into()));
        assert_eq!(
            state.input(key(KeyCode::Enter)),
            Input::Accept("new-agent".parse().unwrap())
        );
    }

    #[test]
    fn empty_enter_and_escape_cancel() {
        let mut state = NamePrompt::default();
        assert_eq!(state.input(key(KeyCode::Enter)), Input::Cancel);
        state.input(key(KeyCode::Char('x')));
        assert_eq!(state.input(key(KeyCode::Esc)), Input::Cancel);
    }
}
