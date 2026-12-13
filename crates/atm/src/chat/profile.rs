//! The selected agent's profile: live status and configured seat details.

use super::agents::short;
use super::app::{Common, BLUE, BOLD, DIM, YELLOW};
use super::feed::Update;
use super::text::{clean, fit, width, wrap};
use atm_core::seat::SeatView;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const HELP: &[(&str, &str)] = &[
    ("j k", "scroll the profile (or use the wheel)"),
    ("e", "edit the selected agent's seat.toml"),
    ("a", "choose the selected agent's skills and MCP servers"),
];
const REFRESH: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
pub(super) enum Seat {
    #[default]
    Reading,
    Known(Box<SeatView>),
    Missing,
    Unavailable,
}

#[derive(Debug, Default)]
pub struct Profile {
    pub home: Option<PathBuf>,
    seat: Seat,
    generation: u64,
    asked: Option<Instant>,
    pending: bool,
    scroll: usize,
}

impl Profile {
    pub fn switched(&mut self) {
        self.reread();
        self.seat = Seat::Reading;
        self.scroll = 0;
    }

    /// Ask again next frame, ignoring any lookup started before the edit completed.
    pub fn reread(&mut self) {
        self.generation += 1;
        self.asked = None;
        self.pending = false;
    }

    /// Ask immediately for a new selection, then again for any edits to the same seat.
    pub fn refresh(&mut self, c: &Common, now: Instant) -> Option<(String, u64)> {
        let id = c.agent()?;
        if self.pending
            || self
                .asked
                .is_some_and(|at| now.duration_since(at) < REFRESH)
        {
            return None;
        }
        self.asked = Some(now);
        self.pending = true;
        Some((id.to_owned(), self.generation))
    }

    pub fn update(&mut self, update: Update) {
        if let Update::Profile(generation, seat) = update {
            if generation == self.generation {
                self.pending = false;
                self.seat = seat;
            }
        }
    }

    pub fn scroll_by(&mut self, by: isize) {
        self.scroll = self.scroll.saturating_add_signed(by);
    }

    /// Draw the visible rows and return the number still hidden below them.
    pub fn draw(&mut self, c: &Common, frame: &mut Frame, area: Rect) -> usize {
        let rows = self.body(c, usize::from(area.width));
        let height = usize::from(area.height);
        let max_scroll = rows.len().saturating_sub(height);
        self.scroll = self.scroll.min(max_scroll);
        let shown: Vec<_> = rows.into_iter().skip(self.scroll).take(height).collect();
        frame.render_widget(Paragraph::new(shown), area);
        max_scroll - self.scroll
    }

    fn body(&self, c: &Common, width_: usize) -> Vec<Line<'static>> {
        let Some(id) = c.agent() else {
            return vec![Line::styled(fit("No agent selected.", width_), DIM)];
        };
        let seat = match &self.seat {
            Seat::Known(seat) => Some(seat.as_ref()),
            _ => None,
        };
        let status = c.status();
        let mut rows = vec![Line::styled(fit(id, width_), BOLD)];
        let summary = seat
            .map(|s| s.summary.as_str())
            .or_else(|| status.map(|s| s.summary.as_str()));
        if let Some(summary) = summary.filter(|s| !s.trim().is_empty()) {
            rows.extend(
                wrap(summary, width_)
                    .into_iter()
                    .map(|row| Line::raw(fit(&row, width_))),
            );
        }
        let (harness, model) = match status {
            Some(s) => (Some(s.harness.as_str()), s.model.as_deref()),
            None => (
                seat.and_then(|s| s.harness.as_deref()),
                seat.and_then(|s| s.model.as_deref()),
            ),
        };
        let effort = seat
            .and_then(|s| s.effort.as_deref())
            .map(|e| format!("{e} effort"));
        let identity: Vec<_> = [harness, model.map(short), effort.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        if !identity.is_empty() {
            rows.push(Line::raw(fit(&identity.join(" · "), width_)));
        }
        let lead = match seat {
            Some(s) => s.lead.as_deref(),
            None => status.and_then(|s| s.lead.as_deref()),
        };
        if let Some(lead) = lead {
            rows.push(Line::from(vec![
                Span::styled(fit("lead: ", width_), BLUE),
                Span::raw(fit(lead, width_.saturating_sub(6))),
            ]));
        }
        let dir = status
            .and_then(|s| s.dir.as_ref())
            .or_else(|| seat.and_then(|s| s.dir.as_ref()));
        let mut body = Body {
            rows,
            width: width_,
        };
        let Some(seat) = seat else {
            body.paths("works in", dir, self.home.as_deref());
            let note = match self.seat {
                Seat::Missing => "No seat; rest is not known.",
                Seat::Unavailable => "Seat details unavailable.",
                _ => "Reading seat…",
            };
            body.rows.push(Line::styled(fit(note, width_), DIM));
            return body.rows;
        };
        body.section("SKILLS", seat.skills.iter().map(|s| s.name.as_str()));
        body.heading("ACCESS");
        body.paths("works in", dir, self.home.as_deref());
        body.paths("may read", &seat.sandbox.ro, self.home.as_deref());
        body.paths("may write", &seat.sandbox.rw, self.home.as_deref());
        if seat.sandbox.offline {
            body.field("network", "off", YELLOW, false);
        } else {
            body.field("network", "on", Style::new(), false);
        }
        let manage = if seat.manage {
            "may start them"
        } else {
            "may not start them"
        };
        body.field("agents", manage, Style::new(), false);
        body.section("MCP SERVERS", seat.mcps.iter().map(|m| m.name.as_str()));
        body.rows
    }
}

struct Body {
    rows: Vec<Line<'static>>,
    width: usize,
}

impl Body {
    fn heading(&mut self, label: &str) {
        self.rows.push(Line::raw(""));
        self.rows.push(Line::styled(fit(label, self.width), DIM));
    }

    fn section<'a>(&mut self, label: &str, names: impl Iterator<Item = &'a str>) {
        let mut names = names.peekable();
        self.heading(label);
        if names.peek().is_none() {
            if let Some(heading) = self.rows.last_mut() {
                heading.spans.push(Span::raw(fit(
                    " none",
                    self.width.saturating_sub(width(label)),
                )));
            }
        } else {
            self.rows
                .extend(names.map(|name| Line::raw(fit(&format!(" {name}"), self.width))));
        }
    }

    fn field(&mut self, label: &str, value: &str, style: Style, keep_end: bool) {
        let label = fit(&format!(" {label:<9} "), self.width.saturating_sub(1));
        let room = self.width.saturating_sub(width(&label));
        let value = if keep_end {
            tail(value, room)
        } else {
            fit(value, room)
        };
        self.rows.push(Line::from(vec![
            Span::styled(label, BLUE),
            Span::styled(value, style),
        ]));
    }

    fn paths<'a>(
        &mut self,
        label: &str,
        paths: impl IntoIterator<Item = &'a PathBuf>,
        home: Option<&Path>,
    ) {
        for (i, path) in paths.into_iter().enumerate() {
            let value = home_path(path, home);
            self.field(if i == 0 { label } else { "" }, &value, Style::new(), true);
        }
    }
}

fn home_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(suffix) if suffix.as_os_str().is_empty() => "~".to_owned(),
        Some(suffix) => format!("~/{}", suffix.display()),
        None => path.display().to_string(),
    }
}

/// Keep the useful end of an overlong path in view.
fn tail(text: &str, max: usize) -> String {
    let text = clean(text).replace('\n', " ");
    if width(&text) <= max {
        return text;
    }
    if max == 0 {
        return String::new();
    }
    let mut start = text.len();
    let mut used = 1;
    for (at, ch) in text.char_indices().rev() {
        used += width(ch.encode_utf8(&mut [0; 4]));
        if used > max {
            break;
        }
        start = at;
    }
    format!("…{}", text.get(start..).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::app::{draw, App, Effect, Kind, Mode, Part};
    use crate::chat::fixtures::{app, key, status, text};
    use atm_core::sandbox::SandboxConfig;
    use atm_core::seat::{McpServer, McpSource, ResolvedMcp, ResolvedSkill, SkillSource};
    use atm_protocol::{StatusLine, Work};
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    fn seat() -> Box<SeatView> {
        Box::new(SeatView {
            name: "chief".into(),
            running: true,
            unboxed: false,
            summary: "Reviews pull requests for changes that might break existing tests".into(),
            lead: Some("core".parse().unwrap()),
            section: Some("not shown".into()),
            voice: Some("secret-voice".parse().unwrap()),
            responsibilities: "not shown".into(),
            soul_bytes: None,
            harness: Some("pi".into()),
            model: Some("other".into()),
            effort: Some("high".into()),
            dir: Some("~/old".into()),
            manage: false,
            sandbox: SandboxConfig {
                ro: vec!["/home/tester/notes".into(), "/opt/docs".into()],
                rw: vec!["/home/tester/projects/demo/.worktrees/test".into()],
                logins: Some(vec!["~/login-not-shown".into()]),
                offline: true,
                ..SandboxConfig::default()
            },
            skills: vec![ResolvedSkill {
                name: "code-review".parse().unwrap(),
                dir: "~/skills/code-review".into(),
                source: SkillSource::Local,
            }],
            mcps: vec![ResolvedMcp {
                name: "pull-requests".parse().unwrap(),
                source: McpSource::Local,
                server: McpServer::Stdio {
                    command: "not shown".into(),
                    args: Vec::new(),
                    env: Default::default(),
                },
            }],
        })
    }

    fn profile(a: &App) -> &Profile {
        let Part::Profile(p) = &a.part else {
            panic!("not a profile")
        };
        p
    }

    fn rows(p: &Profile, c: &Common) -> Vec<String> {
        p.body(c, 30).iter().map(text).collect()
    }

    #[test]
    fn profile_shows_live_identity_and_seat_access_without_private_details() {
        let mut a = app(Kind::Profile);
        let mut live = status("chief", Work::Idle);
        live.model = Some("claude-opus-5-5".into());
        live.dir = Some("/home/tester/work/demo".into());
        a.update(Update::Status(StatusLine {
            agents: vec![live],
            section_names: [("chief".into(), "not shown".into())].into(),
            ..StatusLine::default()
        }));
        let p = Profile {
            home: Some("/home/tester".into()),
            seat: Seat::Known(seat()),
            ..Profile::default()
        };
        assert_eq!(
            rows(&p, &a.common),
            [
                "chief",
                "Reviews pull requests for",
                "changes that might break",
                "existing tests",
                "claude · opus · high effort",
                "lead: core",
                "",
                "SKILLS",
                " code-review",
                "",
                "ACCESS",
                " works in  ~/work/demo",
                " may read  ~/notes",
                "           /opt/docs",
                " may write …mo/.worktrees/test",
                " network   off",
                " agents    may not start them",
                "",
                "MCP SERVERS",
                " pull-requests",
            ]
        );
        let body = p.body(&a.common, 30);
        assert_eq!(body[0].style, BOLD);
        for row in [7, 10, 18] {
            assert_eq!(body[row].style, DIM);
        }
        for row in [5, 11, 12, 14, 15, 16] {
            assert_eq!(body[row].spans[0].style, BLUE);
            let value_style = if row == 15 { YELLOW } else { Style::new() };
            assert_eq!(body[row].spans[1].style, value_style);
        }
        assert_eq!(tail("~/long/folder/界", 4), "…/界");
        assert_eq!(
            home_path(Path::new("/home/tester2/work"), p.home.as_deref()),
            "/home/tester2/work"
        );
    }

    #[test]
    fn empty_sections_take_one_line_and_missing_seats_keep_the_status() {
        let mut a = app(Kind::Profile);
        let mut live = status("chief", Work::Idle);
        live.summary = "From status".into();
        a.update(Update::Status(StatusLine {
            agents: vec![live],
            ..StatusLine::default()
        }));
        let mut s = seat();
        s.lead = None;
        s.skills.clear();
        s.mcps.clear();
        s.sandbox = SandboxConfig::default();
        s.manage = true;
        a.update(Update::Profile(0, Seat::Known(s)));
        let lines = rows(profile(&a), &a.common);
        for line in [
            "SKILLS none",
            "MCP SERVERS none",
            " network   on",
            " agents    may start them",
        ] {
            assert!(lines.iter().any(|r| r == line), "{lines:?}");
        }
        assert!(!lines
            .iter()
            .any(|r| r.starts_with("lead:") || r.starts_with(" may ")));
        a.update(Update::Profile(0, Seat::Missing));
        assert_eq!(
            rows(profile(&a), &a.common),
            [
                "chief",
                "From status",
                "claude · opus",
                " works in  /work/chief",
                "No seat; rest is not known.",
            ]
        );
        a.update(Update::Profile(0, Seat::Unavailable));
        assert_eq!(
            rows(profile(&a), &a.common).last().unwrap(),
            "Seat details unavailable."
        );
    }

    #[test]
    fn refreshes_while_unfocused_and_ignores_replies_from_an_earlier_selection() {
        let mut a = app(Kind::Profile);
        a.common.terminal_focused = false;
        let p = &mut Profile::default();
        let now = Instant::now();
        assert_eq!(p.refresh(&a.common, now), Some(("chief".into(), 0)));
        assert!(
            p.refresh(&a.common, now + REFRESH).is_none(),
            "still pending"
        );
        p.update(Update::Profile(0, Seat::Missing));
        assert!(p.refresh(&a.common, now + Duration::from_secs(2)).is_none());
        assert_eq!(
            p.refresh(&a.common, now + REFRESH),
            Some(("chief".into(), 0))
        );
        p.update(Update::Profile(0, Seat::Known(seat())));
        assert!(rows(p, &a.common).contains(&"SKILLS".to_owned()));
        // Changing away and back still makes the previous request stale.
        p.scroll_by(3);
        a.common.focus = Some("reviewer".into());
        p.switched();
        assert_eq!(
            p.refresh(&a.common, now + REFRESH),
            Some(("reviewer".into(), 1))
        );
        a.common.focus = Some("chief".into());
        p.switched();
        assert_eq!(
            p.refresh(&a.common, now + REFRESH),
            Some(("chief".into(), 2))
        );
        p.update(Update::Profile(0, Seat::Known(seat())));
        assert!(matches!(p.seat, Seat::Reading));
        assert_eq!(p.scroll, 0);
    }

    #[test]
    fn saved_edit_refreshes_the_same_profile_even_with_a_read_pending() {
        let mut a = app(Kind::Profile);
        let now = Instant::now();
        let refresh = |a: &mut App| {
            let Part::Profile(p) = &mut a.part else {
                panic!("not a profile")
            };
            p.refresh(&a.common, now)
        };
        assert_eq!(refresh(&mut a), Some(("chief".into(), 0)));
        a.update(Update::SeatEdited(
            "reviewer".parse().unwrap(),
            Ok(super::super::seat_edit::Outcome::Saved),
        ));
        assert!(refresh(&mut a).is_none(), "another seat was saved");
        a.update(Update::SeatEdited(
            "chief".parse().unwrap(),
            Ok(super::super::seat_edit::Outcome::Saved),
        ));
        assert_eq!(refresh(&mut a), Some(("chief".into(), 1)));
    }

    #[test]
    fn footer_counts_rows_hidden_below_but_not_above() {
        let mut a = app(Kind::Profile);
        a.update(Update::Profile(0, Seat::Known(seat())));
        let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
        let footer = |term: &Terminal<TestBackend>| {
            (0..80)
                .map(|x| term.backend().buffer()[(x, 17)].symbol())
                .collect::<String>()
                .trim()
                .to_owned()
        };
        term.draw(|f| draw(&mut a, f)).unwrap();
        assert_eq!(
            footer(&term),
            "NORMAL  2 more below · j k · p hide · ? keys"
        );
        assert_eq!(Some(term.backend().buffer()[(10, 17)].fg), DIM.fg);
        a.key(key(KeyCode::Char('j')));
        term.draw(|f| draw(&mut a, f)).unwrap();
        assert_eq!(
            footer(&term),
            "NORMAL  1 more below · j k · p hide · ? keys"
        );
        a.key(key(KeyCode::End));
        term.draw(|f| draw(&mut a, f)).unwrap();
        assert_eq!(footer(&term), "NORMAL  j k · p hide · ? keys");
    }

    #[test]
    fn keys_and_wheel_scroll_overflow_and_p_only_toggles_in_normal_mode() {
        let mut a = app(Kind::Profile);
        a.update(Update::Profile(0, Seat::Known(seat())));
        let mut term = Terminal::new(TestBackend::new(32, 6)).unwrap();
        term.draw(|f| draw(&mut a, f)).unwrap();
        assert_eq!(profile(&a).scroll, 0);
        assert!(a.key(key(KeyCode::Char('j'))).is_empty());
        assert_eq!(profile(&a).scroll, 1);
        a.key(key(KeyCode::Char('k')));
        assert_eq!(profile(&a).scroll, 0);
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        a.mouse(wheel);
        assert_eq!(profile(&a).scroll, 3);
        a.key(key(KeyCode::End));
        term.draw(|f| draw(&mut a, f)).unwrap();
        let len = profile(&a).body(&a.common, 30).len();
        assert_eq!(profile(&a).scroll, len - 4);
        assert_eq!(a.key(key(KeyCode::Char('p'))), [Effect::ToggleProfile]);
        a.common.mode = Mode::Command(String::new());
        assert!(a.key(key(KeyCode::Char('p'))).is_empty());
        assert_eq!(a.common.mode, Mode::Command("p".into()));
    }
}
