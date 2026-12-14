//! What the parts' tests share: keys, agents, messages, and a part already showing three agents.

use super::app::{App, Kind, Part};
use super::feed::Update;
use atm_core::message::Message;
use atm_protocol::{AgentStatus, StatusLine, Work};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;

pub fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub fn alt(code: KeyCode) -> KeyEvent {
    let mut k = KeyEvent::new(code, KeyModifiers::ALT);
    k.kind = KeyEventKind::Press;
    k
}

pub fn status(id: &str, work: Work) -> AgentStatus {
    AgentStatus {
        id: id.into(),
        harness: "claude".into(),
        model: Some("opus".into()),
        dir: Some(format!("/work/{id}").into()),
        summary: String::new(),
        work,
        context: Some(38),
        context_tokens: None,
        context_window: None,
        interrupt: true,
        hold: None,
        blocked: vec![],
        unseen: 0,
        untaken: Vec::new(),
        lead: None,
        manage: false,
    }
}

pub fn working(since: u64, step: &str) -> Work {
    Work::Working {
        since,
        step: Some(step.into()),
        message: None,
        from: None,
        schedule: None,
    }
}

/// A part in tmux with the plain composer, regardless of whether the test machine has Vim.
pub fn app(kind: Kind) -> App {
    let mut a = app_with_vim(kind);
    if let Part::Talk(talk) = &mut a.part {
        talk.without_nvim();
    }
    a
}

/// The same fixture with normal detection of nvim, on first entering the box.
pub fn app_with_vim(kind: Kind) -> App {
    let mut a = App::new(kind, None, true);
    a.update(Update::Status(StatusLine {
        agents: vec![
            status("chief", Work::Idle),
            status("designer3", Work::Idle),
            status("reviewer", working(0, "Edit 0042_migration.sql")),
        ],
        ..StatusLine::default()
    }));
    a.common.focus = Some("chief".into());
    a
}

pub fn text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub fn message(id: &str, from: &str, to: &str, body: &str) -> Message {
    Message {
        via_channel: None,
        origin: None,
        firing: None,
        id: id.parse().unwrap(),
        from: from.parse().unwrap(),
        to: to.parse().unwrap(),
        body: body.into(),
        reply_to: None,
        also_answers: Vec::new(),
        blocker: false,
        fyi: false,
        notice: false,
        final_text: false,
        edits: None,
        withdrawn: false,
        images: Vec::new(),
        files: Vec::new(),
        at: 0,
        sent_at: None,
    }
}
