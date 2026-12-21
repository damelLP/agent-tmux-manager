//! Which key calls which action: the one place keys are bound (goal 29). A key only picks an action; what the
//! action does is in app.rs and in each part's own module. Keys that edit text (letters, Backspace, the `:` line's
//! Up, Down and Tab) are typing, not actions.

use super::app::{App, Effect, Kind, Mode};
use super::talk::Action;
use super::text::now_ms;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The most a number before a key can be.
const MAX_COUNT: usize = 9999;

impl App {
    pub fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        self.key_at(key, now_ms())
    }

    pub(super) fn key_at(&mut self, key: KeyEvent, now: u64) -> Vec<Effect> {
        self.track_emoji(|app| app.key_effects(key, now))
    }

    fn key_effects(&mut self, key: KeyEvent, now: u64) -> Vec<Effect> {
        self.converse(Action::StopLooking);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let Mode::CreatingSeat(kept) | Mode::FinishingSeat(_, kept) = &mut self.common.mode {
            if let (Some(text), false) = (kept, ctrl || alt) {
                match key.code {
                    KeyCode::Char(ch) => text.push(ch),
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    _ => (),
                }
            }
            self.unselect();
            return if matches!(self.common.mode, Mode::FinishingSeat(..))
                && key.code == KeyCode::Esc
            {
                self.leave()
            } else {
                Vec::new()
            };
        }
        let space = key.code == KeyCode::Char(' ') && !ctrl && !alt;
        let recent_space = space && self.kind() == Kind::Talk && self.observe_space(now);
        // What the last action said lasts until the next key, which may say something of its own.
        // While writing, only a fault is shown, and it too goes at the next key.
        let fault = self.common.mode == Mode::Insert && matches!(self.common.said, Some(Err(_)));
        if self.common.mode == Mode::Normal || fault {
            self.common.said = None;
        }
        // A selection made with the mouse is shown until the next key.
        self.unselect();
        if self.common.mode == Mode::Normal {
            self.show_update = false;
            self.clear_stop_notice();
            self.clear_dictation_notice();
        }
        if let Some(prefix) = self
            .prefix
            .take()
            .filter(|_| self.common.mode == Mode::Normal)
        {
            self.count = None;
            return match (prefix, ctrl || alt, key.code) {
                ('d', false, KeyCode::Char('d')) => self.agent_stop(),
                ('d', false, KeyCode::Char('s')) => self.section_stop(),
                ('c', false, KeyCode::Char('s')) => self.section_rename(),
                _ => Vec::new(),
            };
        }
        // A number before a moving key repeats it, as Vim's `3j`, wherever Vim's moving keys work. It is for the
        // next key alone, whatever that key is.
        let counts = matches!(
            self.common.mode,
            Mode::Normal | Mode::Output | Mode::Pick(..)
        );
        if let (true, false, KeyCode::Char(digit @ '0'..='9')) = (counts, ctrl || alt, key.code) {
            // A lone 0 is no number.
            if digit != '0' || self.count.is_some() {
                let digit = digit as usize - '0' as usize;
                self.count = Some((self.count.unwrap_or(0) * 10 + digit).min(MAX_COUNT));
                return Vec::new();
            }
        }
        let effects = match self.common.mode.clone() {
            // Any key closes the question; only y confirms it.
            Mode::ConfirmStop(_) if !ctrl && !alt && key.code == KeyCode::Char('y') => {
                self.confirm_stop()
            }
            Mode::ConfirmStop(_) => self.leave(),
            Mode::Dictate { .. } => match key.code {
                KeyCode::Char(' ') if space => self.dictate(now, recent_space),
                KeyCode::Enter if !ctrl && !alt => self.keep_dictation(),
                KeyCode::Esc => self.cancel_dictation(),
                _ => Vec::new(),
            },
            // Any key closes the help; one too long for the body scrolls first, as a `:` command's output does. Only
            // these six keys scroll, each with exactly its own modifier: held with another, they close it too.
            Mode::Help if self.help_last > 0 => match (key.code, key.modifiers) {
                (KeyCode::Char('d'), KeyModifiers::CONTROL) => self.half_down(),
                (KeyCode::Char('u'), KeyModifiers::CONTROL) => self.half_up(),
                (KeyCode::Char('j') | KeyCode::Down, KeyModifiers::NONE) => self.down(),
                (KeyCode::Char('k') | KeyCode::Up, KeyModifiers::NONE) => self.up(),
                _ => self.leave(),
            },
            Mode::Help => self.leave(),
            Mode::Usage if !ctrl && !alt && key.code == KeyCode::Char('r') => self.read_usage(),
            Mode::Usage => self.leave(),
            Mode::Jump(text) => match key.code {
                KeyCode::Esc => self.leave(),
                KeyCode::Enter => self.agent_jump(Some(&text)),
                _ => {
                    self.type_prompt(key);
                    Vec::new()
                }
            },
            Mode::Search(text) => match key.code {
                KeyCode::Esc => self.leave(),
                KeyCode::Enter if !ctrl && !alt => self.search_conversation(Some(text)),
                _ if !ctrl && !alt => {
                    self.type_prompt(key);
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::RenameSection { .. } => match key.code {
                KeyCode::Esc => self.leave(),
                KeyCode::Enter if !ctrl && !alt => self.confirm_section_name(),
                _ if !ctrl && !alt => {
                    self.type_prompt(key);
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::NameSeat { .. } => match key.code {
                KeyCode::Esc => self.leave(),
                KeyCode::Enter if !ctrl && !alt => self.seat_name(),
                _ if !ctrl && !alt => {
                    self.type_prompt(key);
                    Vec::new()
                }
                _ => Vec::new(),
            },
            Mode::NamingSeat(..) if key.code == KeyCode::Esc => self.leave(),
            Mode::NamingSeat(..) => Vec::new(),
            Mode::LoadSeat(_) => self.leave(),
            Mode::ConfirmSeat(_) => match key.code {
                KeyCode::Enter if !ctrl && !alt => self.create_seat(false),
                KeyCode::Char('e') if !ctrl && !alt => self.create_seat(true),
                _ => self.leave(),
            },
            // Creation is handled above. The picker's popup has the keys; one typed before it opened
            // is not for the chat.
            Mode::CreatingSeat(_) | Mode::FinishingSeat(..) | Mode::Choosing => Vec::new(),
            Mode::Command(text) => match key.code {
                KeyCode::Esc => self.leave(),
                KeyCode::Char('c') if ctrl => self.leave(),
                KeyCode::Enter => self.command_line(Some(text)),
                KeyCode::Backspace if text.is_empty() => self.leave(),
                _ => {
                    self.type_command(key);
                    Vec::new()
                }
            },
            Mode::Output => match key.code {
                KeyCode::Esc => self.command_stop(),
                KeyCode::Char('c') if ctrl => self.command_stop(),
                KeyCode::Char('d') if ctrl => self.half_down(),
                KeyCode::Char('u') if ctrl => self.half_up(),
                KeyCode::Char('q') => self.leave(),
                KeyCode::Char('j') | KeyCode::Down => self.down(),
                KeyCode::Char('k') | KeyCode::Up => self.up(),
                KeyCode::Char('g') | KeyCode::Home => self.top(),
                KeyCode::Char('G') | KeyCode::End => self.bottom(),
                _ => Vec::new(),
            },
            Mode::Pick(names, at) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.leave(),
                KeyCode::Enter => match names.get(at) {
                    Some(name) => self.open_pane(Some(name.clone())),
                    None => self.leave(),
                },
                KeyCode::Char('j') | KeyCode::Down => self.down(),
                KeyCode::Char('k') | KeyCode::Up => self.up(),
                _ => Vec::new(),
            },
            // The box gets Vim's keys (including the first Esc), except for the chat's actions below.
            Mode::Insert => match key.code {
                KeyCode::Enter if alt => self.send_held(),
                KeyCode::Enter => self.send(key.modifiers.is_empty()),
                KeyCode::Tab if !ctrl && !alt => self.converse(Action::CycleEmoji(
                    key,
                    key.modifiers.contains(KeyModifiers::SHIFT),
                )),
                KeyCode::BackTab if !ctrl && !alt => self.converse(Action::CycleEmoji(key, true)),
                KeyCode::Char(c @ ('n' | 'p')) if ctrl && !alt => {
                    self.converse(Action::CycleEmoji(key, c == 'p'))
                }
                KeyCode::PageUp if self.vim_mode().is_some() => self.half_up(),
                KeyCode::PageDown if self.vim_mode().is_some() => self.half_down(),
                KeyCode::Char(':') if !ctrl && !alt && self.vim_idle() => self.command_line(None),
                KeyCode::Char('/') if !ctrl && !alt && self.vim_idle() => {
                    self.search_conversation(None)
                }
                KeyCode::Char('?') if !ctrl && !alt && self.vim_idle() => self.help(),
                KeyCode::Char(' ') if space && self.vim_idle() => self.dictate(now, recent_space),
                // The clipboard's picture, where the key would otherwise type nothing. On Vim's keys it stays
                // Vim's (a block selection).
                KeyCode::Char('v') if ctrl && self.writing_text() => self.converse(Action::Picture),
                _ => self.converse(Action::Type(key)),
            },
            Mode::Normal => match key.code {
                KeyCode::Char('c') if ctrl => self.quit(),
                KeyCode::Char('d') if ctrl => self.half_down(),
                KeyCode::Char('u') if ctrl => self.half_up(),
                _ if ctrl => Vec::new(),
                KeyCode::Char('?') => self.help(),
                KeyCode::Esc => self.dismiss(),
                // The reverse of j and k, as vim's n and N.
                KeyCode::Char('J') => self.agent_prev(),
                KeyCode::Char('K') => self.agent_next(),
                KeyCode::Char('n') if !alt && self.searching() => self.search_next(false),
                KeyCode::Char('N') if !alt && self.searching() => self.search_next(true),
                KeyCode::Char('n') if !alt => self.agent_needing_you(false),
                KeyCode::Char('N') if !alt => self.agent_needing_you(true),
                KeyCode::Char('#') => self.section_next(),
                KeyCode::Char('/') if self.kind() == Kind::Talk => self.search_conversation(None),
                KeyCode::Char('/') => self.agent_jump(None),
                KeyCode::Char('f') if !alt => self.agent_jump(None),
                KeyCode::Char(':') => self.command_line(None),
                KeyCode::Char(prefix @ ('c' | 'd')) if !alt => {
                    self.prefix = Some(prefix);
                    Vec::new()
                }
                KeyCode::Char('s') => self.interrupt(),
                KeyCode::Char('t') => self.trace_toggle(),
                KeyCode::Char('p') if !alt => self.profile_toggle(),
                KeyCode::Char('=') => self.layout_default(),
                KeyCode::Char('o') if !alt => self.new_seat(false),
                KeyCode::Char('O') if !alt => self.new_seat(true),
                KeyCode::Char('C') if !alt => self.quick_chat(),
                KeyCode::Char('w') if !alt => self.open_pane(None),
                KeyCode::Char('v') => self.talk_second(),
                KeyCode::Char('i') => self.write(),
                KeyCode::Char('u') if !alt && self.kind() == Kind::Agents => self.read_usage(),
                KeyCode::Char(' ') if space && self.kind() == Kind::Talk => {
                    self.dictate(now, recent_space)
                }
                KeyCode::Char('r') if self.kind() == Kind::Talk => self.converse(Action::Reply),
                KeyCode::Char('e') if self.kind() == Kind::Talk => self.converse(Action::Edit),
                KeyCode::Char('e')
                    if !alt && matches!(self.kind(), Kind::Agents | Kind::Profile) =>
                {
                    self.edit_seat()
                }
                KeyCode::Char('a')
                    if !alt && matches!(self.kind(), Kind::Agents | Kind::Profile) =>
                {
                    self.choose_skills()
                }
                KeyCode::Char('y') if self.kind() == Kind::Talk => self.converse(Action::Copy),
                KeyCode::Enter => match self.kind() {
                    Kind::Agents => self.go_talk(),
                    Kind::Talk => self.write(),
                    Kind::Trace => self.open(),
                    Kind::Profile => Vec::new(),
                },
                KeyCode::Char('j') | KeyCode::Down => self.step_message(1),
                KeyCode::Char('k') | KeyCode::Up => self.step_message(-1),
                KeyCode::Char('g') | KeyCode::Home => self.top(),
                KeyCode::Char('G') | KeyCode::End => self.bottom(),
                _ => Vec::new(),
            },
        };
        self.count = None;
        effects
    }
}
