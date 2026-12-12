//! The agents part: the list of running agents, a section for each lead. It has no state of its own: its
//! selection is the window's focus.

use super::app::{inset, Common, Effect, Mode, BOLD, DIM, GREEN, RED, YELLOW};
use super::text::{countdown, elapsed, fit, width};
use atm_protocol::{AgentStatus, Work};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

/// The keys of this part alone, first in its help.
pub const HELP: &[(&str, &str)] = &[
    ("j k", "move through the list"),
    ("Enter", "go to the talk pane"),
    ("click", "select that agent and write to it"),
    ("dd", "stop the selected agent after asking"),
    ("ds", "stop this section after asking"),
    ("cs", "name this section; empty clears the name"),
    ("e", "edit the selected agent's seat.toml"),
    ("a", "choose the selected agent's skills and MCP servers"),
    ("u", "subscription usage by login"),
];

#[derive(Debug, Default)]
pub struct Agents;

/// The rows of the agents list actually drawn in the last frame, across the full body width.
pub(super) struct HitRows {
    area: Rect,
    owners: Vec<Option<String>>,
}

impl HitRows {
    pub fn contains(&self, at: Position) -> bool {
        self.area.contains(at)
    }

    pub fn agent_at(&self, at: Position) -> Option<&str> {
        if !self.contains(at) {
            return None;
        }
        self.owners.get(usize::from(at.y - self.area.y))?.as_deref()
    }
}

impl Agents {
    /// After a new status: keeps something selected, so the other parts have something to show.
    pub fn keep_selected(&self, c: &Common, previous: &[AgentStatus]) -> Option<String> {
        let still_here = |id: &str| c.agents.iter().any(|a| a.id == id);
        if c.focus.as_deref().is_some_and(still_here) {
            return None;
        }
        let neighbor = previous
            .iter()
            .position(|a| Some(&a.id) == c.focus.as_ref())
            .and_then(|at| {
                previous
                    .iter()
                    .skip(at + 1)
                    .chain(previous.iter().take(at).rev())
                    .find(|a| still_here(&a.id))
            });
        neighbor.or_else(|| c.agents.first()).map(|a| a.id.clone())
    }

    /// Down (`by` > 0) or up the list: selects another agent.
    pub fn scroll_by(&self, c: &Common, by: isize) -> Vec<Effect> {
        let step = by.clamp(-(c.agents.len() as isize), c.agents.len() as isize);
        let target = match by {
            isize::MIN => c.agents.first().map(|a| a.id.clone()),
            isize::MAX => c.agents.last().map(|a| a.id.clone()),
            _ => {
                let current = c
                    .focus
                    .as_ref()
                    .and_then(|f| c.agents.iter().position(|a| &a.id == f))
                    .unwrap_or(0) as isize;
                let at = (current + step).clamp(0, (c.agents.len() as isize - 1).max(0));
                c.agents.get(at as usize).map(|a| a.id.clone())
            }
        };
        target.map(Effect::Focus).into_iter().collect()
    }

    /// The list in `area`: the selected agent stays in view, a third of the way down once the list is longer.
    pub(super) fn draw(&self, c: &Common, frame: &mut Frame, area: Rect, now: u64) -> HitRows {
        let inner = inset(area);
        let (rows, selected) = body(c, inner.width as usize, now);
        let height = area.height as usize;
        let top = selected
            .map_or(0, |row| row.saturating_sub(height / 3))
            .min(rows.len().saturating_sub(height));
        let (shown, owners): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .skip(top)
            .take(height)
            .map(|row| (row.line, row.agent.map(str::to_owned)))
            .unzip();
        frame.render_widget(Paragraph::new(shown), inner);
        HitRows { area, owners }
    }
}

/// The agent a seat reports to. A person leads no section, and nobody leads itself.
fn lead(a: &AgentStatus) -> Option<&str> {
    a.lead
        .as_deref()
        .filter(|lead| !lead.starts_with('@') && *lead != a.id)
}

/// Every managing seat heads a section, with or without a lead or reports. Other seats head one only when
/// agents report to them; otherwise they join their lead's section, or sit at the top if they have no lead.
pub(crate) fn section<'a>(a: &'a AgentStatus, all: &'a [AgentStatus]) -> Option<&'a str> {
    if a.manage || all.iter().any(|other| lead(other) == Some(a.id.as_str())) {
        Some(&a.id)
    } else {
        lead(a)
    }
}

/// The agents in the order the list shows them: those in no section, then each lead's section, the lead first.
/// A lead's section comes before those of the leads under it, and sections side by side go by name. Within a
/// section the order the daemon gave is kept. A lead that is not running still gives its agents their section.
pub fn arrange(agents: Vec<AgentStatus>) -> Vec<AgentStatus> {
    // A section's place: the leads from the top of the tree down to its own. Leads that report to each other in
    // a ring have no top: the walk stops where it comes round.
    let place = |a: &AgentStatus| {
        let mut path: Vec<String> = Vec::new();
        let mut head = section(a, &agents);
        while let Some(name) = head.filter(|name| !path.iter().any(|p| p == name)) {
            path.insert(0, name.to_owned());
            head = agents.iter().find(|a| a.id == name).and_then(lead);
        }
        (path, section(a, &agents) != Some(a.id.as_str()))
    };
    let places: Vec<_> = agents.iter().map(place).collect();
    let mut placed: Vec<_> = places.into_iter().zip(agents).collect();
    placed.sort_by(|(a, _), (b, _)| a.cmp(b));
    placed.into_iter().map(|(_, a)| a).collect()
}

/// The head of the selected agent's section, including a head that is not running.
pub fn section_head(c: &Common) -> Option<&str> {
    section(c.status()?, &c.agents)
}

pub fn section_title<'a>(c: &'a Common, head: &'a str) -> &'a str {
    c.section_names.get(head).map_or(head, String::as_str)
}

/// The members of `id`'s displayed section, in display order (lead first, when present).
pub fn section_members(c: &Common, id: &str) -> Option<Vec<String>> {
    let all = &c.agents;
    let head = section(all.iter().find(|a| a.id == id)?, all)?;
    Some(
        all.iter()
            .filter(|a| section(a, all) == Some(head))
            .map(|a| a.id.clone())
            .collect(),
    )
}

/// The first agent of the section after the selected agent's, wrapping round to the top of the list, `times`
/// over. `None` when the list has no sections to move between.
pub fn next_section(c: &Common, times: usize) -> Option<String> {
    let all = &c.agents;
    // Where each stretch of the list starts: the agents on top, then each section.
    let mut prior = None;
    let starts: Vec<usize> = all
        .iter()
        .enumerate()
        .filter_map(|(i, a)| {
            let here = section(a, all);
            (prior.replace(here) != Some(here)).then_some(i)
        })
        .collect();
    if starts.len() < 2 {
        return None;
    }
    let at = c.focus.as_ref();
    let mut at = at.and_then(|f| all.iter().position(|a| &a.id == f));
    for _ in 0..times {
        let next = starts.iter().find(|&&start| Some(start) > at);
        at = Some(*next.unwrap_or(&0));
    }
    at.and_then(|at| all.get(at)).map(|a| a.id.clone())
}

/// A model's name as the list shows it: the first word after the maker's, `opus` for `claude-opus-5-5` and `sol`
/// for `openai-codex/gpt-6.2-sol:high`. A name with no such word is shown whole, less its provider and effort.
pub(crate) fn short(model: &str) -> &str {
    let name = model.rsplit('/').next().unwrap_or(model);
    let name = name.split(':').next().unwrap_or(name);
    let mut words = name
        .split('-')
        .filter(|word| !word.is_empty() && word.chars().all(char::is_alphabetic));
    words.nth(1).unwrap_or(name)
}

/// A section's title with a rule to the edge.
fn heading(name: &str, width_: usize) -> Line<'static> {
    let name = fit(name, width_.saturating_sub(2));
    let rule = "─".repeat(width_.saturating_sub(width(&name) + 1));
    Line::from(vec![Span::raw(format!("{name} ")), Span::styled(rule, DIM)])
}

struct Row<'a> {
    line: Line<'static>,
    agent: Option<&'a str>,
}

impl Row<'_> {
    fn unowned(line: Line<'static>) -> Self {
        Self { line, agent: None }
    }
}

/// The list's rows, their owners, and where the selected agent starts. `c.agents` is in `arrange` order.
fn body(c: &Common, width_: usize, now: u64) -> (Vec<Row<'_>>, Option<usize>) {
    if c.agents.is_empty() {
        return (
            vec![Row::unowned(Line::styled(
                fit("no agents running", width_),
                DIM,
            ))],
            None,
        );
    }
    let mut rows = Vec::new();
    let mut selected = None;
    let mut within = None;
    for a in &c.agents {
        let section = section(a, &c.agents);
        if let Some(head) = section.filter(|_| section != within) {
            if !rows.is_empty() {
                rows.push(Row::unowned(Line::raw("")));
            }
            rows.push(Row::unowned(heading(section_title(c, head), width_)));
        }
        within = section;
        let on = c.focus.as_deref() == Some(a.id.as_str());
        if on {
            selected = Some(rows.len());
        }
        let mut agent_rows = agent_rows(a, width_, now, on);
        if matches!(&c.mode, Mode::ConfirmStop(ids) if ids.contains(&a.id)) {
            for row in &mut agent_rows {
                for span in &mut row.spans {
                    span.style = span.style.patch(RED);
                }
            }
        }
        rows.extend(agent_rows.into_iter().map(|line| Row {
            line,
            agent: Some(&a.id),
        }));
    }
    // Room below the agents is left for groups, which are parked.
    rows.push(Row::unowned(Line::raw("")));
    (rows, selected)
}

/// Pane height needed for the full list (in display order), including the title and footer.
pub(super) fn rows_needed(agents: &[AgentStatus]) -> usize {
    let mut rows = 0;
    let mut within = None;
    for agent in agents {
        let section = section(agent, agents);
        if section.is_some() && section != within {
            rows += if rows == 0 { 1 } else { 2 };
        }
        within = section;
        rows += 1 + usize::from(
            blocked(agent) || agent.hold.is_some() || matches!(agent.work, Work::Working { .. }),
        );
    }
    // The list ends with a blank row, or shows "no agents running" instead.
    rows + 3
}

pub(crate) fn blocked(a: &AgentStatus) -> bool {
    !a.blocked.is_empty()
}

/// The marker before an agent: red for blocked on you, half for working, full green for idle.
fn glyph(a: &AgentStatus) -> Span<'static> {
    if blocked(a) {
        Span::styled("●", RED)
    } else if matches!(a.work, Work::Working { .. }) {
        Span::styled("◐", YELLOW)
    } else {
        Span::styled("●", GREEN)
    }
}

/// The working indicator's text: `2m · Edit 0042_migr…`.
pub fn working(a: &AgentStatus, now: u64) -> Option<String> {
    match &a.work {
        Work::Working { since, step, .. } => Some(format!(
            "{} · {}",
            elapsed(now.saturating_sub(*since)),
            step.as_deref().unwrap_or("working")
        )),
        Work::Idle => None,
    }
}

/// One agent in the list: its line, and a second line while it works, is blocked on you or is held.
pub fn agent_rows(a: &AgentStatus, width_: usize, now: u64, selected: bool) -> Vec<Line<'static>> {
    let mut right = Vec::new();
    if let Some(model) = &a.model {
        // Cleaned like every other field from the daemon.
        right.push(fit(short(model), width_));
    }
    if let Some(c) = a.context {
        right.push(format!("{c:>2}%"));
    }
    let unseen = if a.unseen > 0 {
        format!(" {}", a.unseen)
    } else {
        String::new()
    };
    // `● id 1` must fit; model and context go first when the column is narrow.
    let id_room = |right_len: usize| width_.saturating_sub(2 + width(&unseen) + right_len);
    let mut right_text = right.join(" ");
    while !right.is_empty() && id_room(width(&right_text) + 1) < a.id.chars().count().min(10) {
        right.remove(0);
        right_text = right.join(" ");
    }
    let right_len = if right_text.is_empty() {
        0
    } else {
        width(&right_text) + 1
    };
    let id = fit(&a.id, id_room(right_len));
    let pad = width_.saturating_sub(2 + width(&id) + width(&unseen) + right_len);
    let base = if selected {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new()
    };
    let mut first = vec![glyph(a), Span::styled(format!(" {id}"), base.patch(BOLD))];
    first.push(Span::styled(unseen, RED));
    first.push(Span::styled(" ".repeat(pad), base));
    if !right_text.is_empty() {
        first.push(Span::styled(format!(" {right_text}"), DIM));
    }
    let mut rows = vec![Line::from(first)];
    let indent = "   ";
    let room = width_.saturating_sub(indent.len());
    if blocked(a) {
        let since = match &a.work {
            Work::Working { since, .. } => format!("{} · ", elapsed(now.saturating_sub(*since))),
            Work::Idle => String::new(),
        };
        rows.push(Line::styled(
            format!("{indent}{}", fit(&format!("{since}blocked on you"), room)),
            RED,
        ));
    } else if let Some(hold) = &a.hold {
        let left = countdown(hold.until.saturating_sub(now));
        rows.push(Line::styled(
            format!(
                "{indent}{}",
                fit(&format!("held for {} {left}", hold.by), room)
            ),
            YELLOW,
        ));
    } else if let Some(w) = working(a, now) {
        rows.push(Line::styled(format!("{indent}{}", fit(&w, room)), DIM));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::app::App;
    use crate::chat::app::Kind;
    use crate::chat::feed::Update;
    use crate::chat::fixtures::{app, key, status, text, working};
    use atm_protocol::{Hold, StatusLine, StopResult, StopSchedules};
    use ratatui::crossterm::event::KeyCode;

    #[test]
    fn pane_height_accounts_for_section_headings_and_activity_rows() {
        let mut list = app(Kind::Agents);
        assert_eq!(rows_needed(&[]), 3);
        list.common.agents[1].lead = Some("chief".into());
        list.common.agents[2].lead = Some("chief".into());
        let a = status("other", Work::Idle);
        list.common.agents.insert(0, a);
        assert_eq!(rows_needed(&list.common.agents), 10);
        assert_eq!(
            rows_needed(&list.common.agents),
            body(&list.common, 30, 0).0.len() + 2
        );
    }

    #[test]
    fn the_agents_part_selects_the_first_agent_when_nothing_is() {
        let mut a = App::new(Kind::Agents, None, true);
        let effects = a.update(Update::Status(StatusLine {
            agents: vec![status("chief", Work::Idle)],
            ..StatusLine::default()
        }));
        assert_eq!(effects, [Effect::Focus("chief".into())]);
        // A following part leaves the choice to the list.
        let mut t = App::new(Kind::Talk, None, true);
        assert!(t
            .update(Update::Status(StatusLine {
                agents: vec![status("chief", Work::Idle)],
                ..StatusLine::default()
            }))
            .is_empty());
    }

    #[test]
    fn j_and_k_move_the_list_and_change_focus() {
        let mut a = app(Kind::Agents);
        assert_eq!(
            a.key(key(KeyCode::Char('j'))),
            [Effect::Focus("designer3".into())]
        );
        a.common.focus = Some("reviewer".into());
        assert_eq!(
            a.key(key(KeyCode::Char('j'))),
            [Effect::Focus("reviewer".into())],
            "stops at the end"
        );
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [Effect::GoTalk { insert: false }]
        );
        assert_eq!(
            a.key(key(KeyCode::Char('i'))),
            [Effect::GoTalk { insert: true }]
        );
    }

    #[test]
    fn the_list_draws_in_30_columns() {
        let mut a = status(
            "builder-i12-with-a-long-name",
            working(0, "cargo test -p atmd --all-features"),
        );
        a.model = Some("openai-codex/gpt-5.6-luna".into());
        a.unseen = 3;
        let now = 14 * 60_000;
        for w in [30, 20, 12] {
            let rows = agent_rows(&a, w, now, true);
            for row in &rows {
                assert!(width(&text(row)) <= w, "{w}: '{}'", text(row));
            }
        }
        let rows = agent_rows(&a, 30, now, false);
        assert!(text(&rows[0]).contains(" 3"), "{}", text(&rows[0]));
        assert!(
            text(&rows[1]).starts_with("   14m · cargo"),
            "{}",
            text(&rows[1])
        );

        let mut b = status("designer3", working(0, "x"));
        b.blocked = vec!["m31".into()];
        assert!(text(&agent_rows(&b, 30, 240_000, false)[1]).contains("4m · blocked on you"));
        let mut h = status("reviewer", Work::Idle);
        h.hold = Some(Hold {
            by: "@ada".parse().unwrap(),
            until: 112_000,
            kept: 0,
        });
        assert!(text(&agent_rows(&h, 30, 0, false)[1]).contains("held for @ada 1:52"));
        assert_eq!(
            agent_rows(&status("chief", Work::Idle), 30, 0, false).len(),
            1
        );
    }

    /// An agent that reports to `lead`.
    fn under(id: &str, lead: &str) -> AgentStatus {
        let mut a = status(id, Work::Idle);
        a.lead = Some(lead.into());
        a
    }

    /// The agents part after the daemon's status lists `agents`.
    fn listing(agents: Vec<AgentStatus>) -> App {
        let mut a = App::new(Kind::Agents, None, true);
        a.update(Update::Status(StatusLine {
            agents,
            ..StatusLine::default()
        }));
        a
    }

    fn ids(a: &App) -> Vec<&str> {
        a.common.agents.iter().map(|a| a.id.as_str()).collect()
    }

    fn press(a: &mut App, keys: &str) -> Vec<Effect> {
        keys.chars()
            .flat_map(|ch| a.key(key(KeyCode::Char(ch))))
            .collect()
    }

    #[test]
    fn dd_confirms_the_selected_agent_and_only_y_stops_it() {
        let mut a = app(Kind::Agents);
        a.common.focus = Some("reviewer".into());
        assert!(press(&mut a, "d").is_empty());
        assert_eq!(text(&a.footer(30).0), "NORMAL  d");
        assert!(press(&mut a, "d").is_empty());
        assert_eq!(text(&a.footer(30).0), "stop reviewer? y / n");
        for cancel in [
            KeyCode::Char('n'),
            KeyCode::Esc,
            KeyCode::Char('s'),
            KeyCode::Char('j'),
            KeyCode::Char('3'),
        ] {
            assert!(a.key(key(cancel)).is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
            assert!(press(&mut a, "dd").is_empty());
        }
        assert_eq!(press(&mut a, "y"), [Effect::StopAgent("reviewer".into())]);
        assert_eq!(text(&a.footer(30).0), "stopping…");
        assert_eq!(
            press(&mut a, "ddyy"),
            [],
            "do not enqueue another stop while it runs"
        );
    }

    #[test]
    fn an_unmatched_d_drops_the_key_and_section_needs_a_heading() {
        let mut a = app(Kind::Agents);
        assert!(press(&mut a, "3dj").is_empty());
        assert_eq!(a.common.focus.as_deref(), Some("chief"));
        assert_eq!(press(&mut a, "j"), [Effect::Focus("designer3".into())]);
        assert!(press(&mut a, "ds").is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(text(&a.footer(30).0), "NORMAL  not in a section");
        assert_eq!(press(&mut a, "s"), [Effect::Interrupt("chief".into())]);
    }

    #[test]
    fn custom_headings_are_cut_to_width_without_merging_or_reordering_sections() {
        let mut a = listing(vec![under("reviewer", "ci"), under("designer", "ux")]);
        a.common.focus = Some("reviewer".into());
        assert!(text(&body(&a.common, 30, 0).0[0].line).starts_with("ci ─"));
        let name = "A section name much wider than this pane";
        a.update(Update::Status(StatusLine {
            agents: a.common.agents.clone(),
            section_names: [("ci".into(), name.into()), ("ux".into(), name.into())].into(),
            ..StatusLine::default()
        }));
        let (rows, _) = body(&a.common, 18, 0);
        let titles: Vec<_> = rows
            .iter()
            .map(|row| text(&row.line))
            .filter(|line| line.starts_with("A section name"))
            .collect();
        assert_eq!(
            titles.len(),
            2,
            "both section heads may have the same title"
        );
        assert!(titles
            .iter()
            .all(|line| width(line) <= 18 && line.contains('…')));
        assert_eq!(ids(&a), ["reviewer", "designer"]);
        assert_eq!(press(&mut a, "#"), [Effect::Focus("designer".into())]);
        press(&mut a, "ds");
        assert_eq!(a.common.mode, Mode::ConfirmStop(vec!["reviewer".into()]));
    }

    #[test]
    fn cs_starts_empty_and_targets_the_head_even_if_selection_changes() {
        let mut a = listing(vec![under("designer", "ux"), under("reviewer", "core")]);
        a.common.focus = Some("designer".into());
        a.common.section_names.insert("ux".into(), "design".into());
        assert!(press(&mut a, "c").is_empty());
        assert_eq!(text(&a.footer(30).0), "NORMAL  c");
        assert!(press(&mut a, "s").is_empty());
        assert_eq!(
            a.common.mode,
            Mode::RenameSection {
                head: "ux".into(),
                text: String::new()
            }
        );
        let (line, cursor) = a.footer(30);
        assert_eq!(text(&line), "name design: ");
        assert_eq!(cursor, Some(13));
        a.paste("  Studio Work ");
        a.common.focus = Some("reviewer".into());
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [Effect::RenameSection {
                head: "ux".into(),
                text: "  Studio Work ".into()
            }]
        );
        assert_eq!(a.common.mode, Mode::Normal);
        a.update(Update::Said(Ok("section named".into())));
        assert_eq!(
            section_title(&a.common, "ux"),
            "design",
            "wait for the status stream"
        );
        a.common.focus = Some("designer".into());
        press(&mut a, "cs");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [Effect::RenameSection {
                head: "ux".into(),
                text: String::new()
            }]
        );
    }

    #[test]
    fn cs_takes_at_most_forty_characters_from_keys_or_paste() {
        let mut a = listing(vec![under("designer", "ux")]);
        press(&mut a, "cs");
        press(&mut a, &"x".repeat(39));
        press(&mut a, "界z");
        assert_eq!(
            a.common.mode,
            Mode::RenameSection {
                head: "ux".into(),
                text: format!("{}界", "x".repeat(39))
            }
        );
        a.key(key(KeyCode::Backspace));
        a.key(key(KeyCode::Backspace));
        a.paste("\r語more");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [Effect::RenameSection {
                head: "ux".into(),
                text: format!("{} 語", "x".repeat(38))
            }]
        );
    }

    #[test]
    fn cs_cancels_without_effect_and_is_only_for_a_section_in_the_agents_list() {
        let mut a = listing(vec![under("designer", "ux")]);
        assert!(press(&mut a, "cj").is_empty(), "unmatched c drops j");
        press(&mut a, "cs");
        press(&mut a, "never-sent");
        assert!(a.key(key(KeyCode::Esc)).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert!(a
            .key(key(KeyCode::Enter))
            .iter()
            .all(|e| !matches!(e, Effect::RenameSection { .. })));
        let mut a = app(Kind::Agents);
        assert!(press(&mut a, "cs").is_empty());
        assert_eq!(text(&a.footer(30).0), "NORMAL  not in a section");
        assert_eq!(press(&mut a, "s"), [Effect::Interrupt("chief".into())]);
        let mut talk = app(Kind::Talk);
        assert!(press(&mut talk, "cs").is_empty());
        assert_eq!(talk.common.mode, Mode::Normal);
    }

    #[test]
    fn the_stop_prompt_truncates_the_name_not_the_question() {
        let id = "a-very-long-agent-name-for-this-pane";
        let mut a = listing(vec![status(id, Work::Idle)]);
        a.common.focus = Some(id.into());
        press(&mut a, "dd");
        let prompt = text(&a.footer(30).0);
        assert!(
            prompt.starts_with("stop a-very-long-") && prompt.ends_with("…? y / n"),
            "{prompt}"
        );
        assert_eq!(width(&prompt), 30);
        assert_eq!(press(&mut a, "y"), [Effect::StopAgent(id.into())]);
    }

    #[test]
    fn ds_marks_every_row_of_the_fixed_section_and_confirms_lead_first() {
        let mut core = status("core", working(0, "Bash running tests"));
        core.lead = Some("chief".into());
        let mut a = listing(vec![
            under("builder", "core"),
            core,
            under("tester", "core"),
            under("ux", "core"),
            under("designer", "ux"),
            status("chief", Work::Idle),
        ]);
        a.common.focus = Some("tester".into());
        assert!(press(&mut a, "4ds").is_empty());
        assert_eq!(text(&a.footer(30).0), "stop these 3? y / n");
        let mut agents = a.common.agents.clone();
        agents.push(under("new-helper", "core"));
        a.update(Update::Status(StatusLine {
            agents,
            ..StatusLine::default()
        }));
        let rows = body(&a.common, 30, 0).0;
        let highlighted: Vec<_> = rows
            .iter()
            .filter(|row| {
                !row.line.spans.is_empty()
                    && row.line.spans.iter().all(|span| span.style.fg == RED.fg)
            })
            .map(|row| text(&row.line))
            .collect();
        assert_eq!(highlighted.len(), 4, "{highlighted:?}");
        for (row, name) in
            highlighted
                .iter()
                .zip(["core", "Bash running tests", "builder", "tester"])
        {
            assert!(row.contains(name), "{row}");
        }
        assert_eq!(
            press(&mut a, "y"),
            ["core", "builder", "tester"].map(|id| Effect::StopAgent(id.into()))
        );
    }

    #[test]
    fn stop_progress_reports_failures_and_selects_the_nearest_survivor() {
        let mut a = listing(vec![
            status("chief", Work::Idle),
            status("ux", Work::Idle),
            under("designer", "ux"),
            under("writer", "ux"),
        ]);
        a.common.focus = Some("designer".into());
        assert_eq!(press(&mut a, "dsy").len(), 3);
        let result = |id: &str| {
            Ok(StopResult {
                id: id.into(),
                was_running: true,
                schedules: None,
            })
        };
        a.update(Update::AgentStopped(result("ux")));
        a.update(Update::AgentStopped(result("writer")));
        assert_eq!(text(&a.footer(30).0), "stopping…");
        a.update(Update::AgentStopped(Err("designer is busy".into())));
        assert_eq!(text(&a.footer(30).0), "2 stopped; designer is busy");

        for (gone, neighbor) in [("designer3", "reviewer"), ("reviewer", "designer3")] {
            let mut a = app(Kind::Agents);
            a.common.focus = Some(gone.into());
            assert_eq!(press(&mut a, "ddy"), [Effect::StopAgent(gone.into())]);
            a.update(Update::AgentStopped(result(gone)));
            let agents = a
                .common
                .agents
                .iter()
                .filter(|a| a.id != gone)
                .cloned()
                .collect();
            assert_eq!(
                a.update(Update::Status(StatusLine {
                    agents,
                    ..StatusLine::default()
                })),
                [Effect::Focus(neighbor.into())]
            );
            a.switched();
            assert_eq!(text(&a.footer(30).0), format!("{gone} stopped"));
        }
    }

    #[test]
    fn consecutive_stop_statuses_choose_the_next_survivor_before_focus_effects_run() {
        let mut a = listing(vec![
            status("chief", Work::Idle),
            status("core", Work::Idle),
            under("reviewer", "core"),
            under("builder-i12", "core"),
            status("ux", Work::Idle),
            under("designer3", "ux"),
        ]);
        a.common.focus = Some("reviewer".into());
        assert_eq!(press(&mut a, "dsy").len(), 3);

        let mut agents = a.common.agents.clone();
        agents.retain(|a| !matches!(a.id.as_str(), "core" | "reviewer"));
        assert_eq!(
            a.update(Update::Status(StatusLine {
                agents: agents.clone(),
                ..StatusLine::default()
            })),
            [Effect::Focus("builder-i12".into())]
        );
        assert_eq!(a.common.focus.as_deref(), Some("builder-i12"));

        // The runner has not carried out the first Focus effect yet.
        agents.retain(|a| a.id != "builder-i12");
        assert_eq!(
            a.update(Update::Status(StatusLine {
                agents,
                ..StatusLine::default()
            })),
            [Effect::Focus("ux".into())]
        );
        assert_eq!(a.common.focus.as_deref(), Some("ux"));
    }

    #[test]
    fn a_stopped_seats_schedule_notice_is_only_added_when_it_fits() {
        let mut a = app(Kind::Agents);
        press(&mut a, "ddy");
        a.update(Update::AgentStopped(Ok(StopResult {
            id: "chief".into(),
            was_running: true,
            schedules: Some(StopSchedules {
                count: 1,
                next: 0,
                tz: "UTC".into(),
            }),
        })));
        assert_eq!(text(&a.footer(30).0), "chief stopped");
        let full = text(&a.footer(250).0);
        assert!(full.starts_with("chief stopped; chief has 1 live schedule;"));
        assert!(full.contains("and atmd will start chief for it"));
    }

    #[test]
    fn talk_and_trace_show_the_d_prefix_but_only_agents_can_stop() {
        for kind in [Kind::Talk, Kind::Trace] {
            let mut a = app(kind);
            let normal = text(&a.footer(80).0);
            for second in ['d', 's'] {
                assert!(press(&mut a, "d").is_empty());
                assert_eq!(text(&a.footer(80).0), "NORMAL  d");
                assert!(a.key(key(KeyCode::Char(second))).is_empty());
                assert_eq!(
                    text(&a.footer(80).0),
                    "NORMAL  dd and ds stop agents from the agents list"
                );
                assert_eq!(a.common.mode, Mode::Normal);
            }
            for cancel in [KeyCode::Char('j'), KeyCode::Char('K'), KeyCode::Esc] {
                assert!(press(&mut a, "d").is_empty());
                assert!(a.key(key(cancel)).is_empty());
                assert_eq!(text(&a.footer(80).0), normal);
                assert_eq!(a.common.focus.as_deref(), Some("chief"));
                assert_eq!(a.common.mode, Mode::Normal);
            }
            assert_eq!(press(&mut a, "s"), [Effect::Interrupt("chief".into())]);
        }
    }

    #[test]
    fn agents_are_listed_by_the_lead_they_report_to() {
        // As the daemon lists them: by name.
        let a = listing(vec![
            under("builder", "core"),
            status("chief", Work::Idle),
            under("core", "chief"),
            under("designer", "ux"),
            under("helper", "chief"),
            status("pi-1", Work::Idle),
            under("polish", "ux"),
            under("tester", "core"),
            under("ux", "core"),
        ]);
        assert_eq!(
            ids(&a),
            ["pi-1", "chief", "helper", "core", "builder", "tester", "ux", "designer", "polish"],
            "no section first; then each section, its lead first; a lead's section before those under it"
        );
        let (rows, _) = body(&a.common, 30, 0);
        let shown: Vec<String> = rows.iter().map(|row| text(&row.line)).collect();
        assert!(shown[0].contains("pi-1"), "no heading on top: {shown:?}");
        assert_eq!(shown[1], "");
        assert_eq!(shown[2], format!("chief {}", "─".repeat(24)));
        assert!(shown[3].contains("chief") && shown[4].contains("helper"));
        assert_eq!(shown[5], "");
        assert_eq!(shown[6], format!("core {}", "─".repeat(25)));
        let headings = shown.iter().filter(|row| row.ends_with('─')).count();
        assert_eq!(headings, 3, "{shown:?}");
        for w in [30, 12, 3] {
            for row in &body(&a.common, w, 0).0 {
                assert!(width(&text(&row.line)) <= w, "{w}: '{}'", text(&row.line));
            }
        }
    }

    #[test]
    fn a_managing_seat_heads_its_own_section_with_or_without_a_lead() {
        let mut a = listing(vec![
            status("chief", Work::Idle),
            AgentStatus {
                manage: true,
                ..under("editor", "chief")
            },
            under("helper", "chief"),
            AgentStatus {
                manage: true,
                ..status("solo", Work::Idle)
            },
            status("loose", Work::Idle),
        ]);
        assert_eq!(ids(&a), ["loose", "chief", "helper", "editor", "solo"]);
        assert_eq!(section_members(&a.common, "loose"), None);
        assert_eq!(section_members(&a.common, "solo").unwrap(), ["solo"]);
        assert_eq!(
            section_members(&a.common, "helper").unwrap(),
            ["chief", "helper"]
        );
        assert_eq!(section_members(&a.common, "editor").unwrap(), ["editor"]);
        a.common.focus = Some("solo".into());
        assert!(body(&a.common, 30, 0)
            .0
            .iter()
            .any(|row| text(&row.line).starts_with("solo ─")));
        assert!(press(&mut a, "cs").is_empty());
        assert_eq!(
            a.common.mode,
            Mode::RenameSection {
                head: "solo".into(),
                text: String::new()
            }
        );
    }

    #[test]
    fn a_section_needs_no_running_lead_and_a_person_leads_none() {
        let mut a = listing(vec![
            under("a", "gone"),
            under("b", "@owner"),
            under("c", "c"),
            under("d", "gone"),
        ]);
        assert_eq!(ids(&a), ["b", "c", "a", "d"]);
        a.common.focus = Some("a".into());
        let (rows, selected) = body(&a.common, 30, 0);
        assert!(
            text(&rows[3].line).starts_with("gone ─"),
            "{}",
            text(&rows[3].line)
        );
        assert_eq!(selected, Some(4), "the heading is not the agent's row");
        // With no leads at all the list is as the daemon gave it, and has no headings.
        let plain = listing(vec![status("b", Work::Idle), status("a", Work::Idle)]);
        assert_eq!(ids(&plain), ["b", "a"]);
        assert!(body(&plain.common, 30, 0)
            .0
            .iter()
            .all(|row| !text(&row.line).contains('─')));
    }

    #[test]
    fn hash_goes_to_the_next_section_from_any_part() {
        let agents = || {
            vec![
                under("builder", "core"),
                status("chief", Work::Idle),
                status("core", Work::Idle),
                under("designer", "ux"),
                status("pi-1", Work::Idle),
                under("tester", "core"),
            ]
        };
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = App::new(kind, None, true);
            a.update(Update::Status(StatusLine {
                agents: agents(),
                ..StatusLine::default()
            }));
            assert_eq!(
                ids(&a),
                ["chief", "pi-1", "core", "builder", "tester", "designer"]
            );
            // From the agents on top to the first section, from inside a section to the next, then round.
            for (from, to) in [
                ("chief", "core"),
                ("pi-1", "core"),
                ("builder", "designer"),
                ("designer", "chief"),
            ] {
                a.common.focus = Some(from.into());
                assert_eq!(
                    a.key(key(KeyCode::Char('#'))),
                    [Effect::Focus(to.into())],
                    "{kind:?} from {from}"
                );
            }
        }
        // A list with no sections has nowhere to go.
        let mut plain = listing(vec![status("a", Work::Idle), status("b", Work::Idle)]);
        plain.common.focus = Some("b".into());
        assert!(plain.key(key(KeyCode::Char('#'))).is_empty());
    }

    #[test]
    fn a_number_before_a_moving_key_repeats_it() {
        let press = |a: &mut App, keys: &str| {
            let mut last = Vec::new();
            for c in keys.chars() {
                last = a.key(key(KeyCode::Char(c)));
            }
            last
        };
        let agents = || {
            vec![
                status("a", Work::Idle),
                status("b", Work::Idle),
                status("c", Work::Idle),
                under("d", "lead"),
                under("e", "lead"),
                under("f", "other"),
            ]
        };
        let mut a = listing(agents());
        a.common.focus = Some("a".into());
        assert_eq!(press(&mut a, "3j"), [Effect::Focus("d".into())]);
        assert_eq!(
            press(&mut a, "12j"),
            [Effect::Focus("f".into())],
            "stops at the end"
        );
        a.common.focus = Some("f".into());
        assert_eq!(press(&mut a, "2k"), [Effect::Focus("d".into())]);
        // While the number waits, the last row shows it; the key after it takes it away.
        a.common.focus = Some("a".into());
        assert!(press(&mut a, "4").is_empty());
        assert_eq!(text(&a.footer(30).0).trim_end(), "NORMAL  4");
        assert_eq!(press(&mut a, "j"), [Effect::Focus("e".into())]);
        assert!(text(&a.footer(30).0).contains("? keys"));
        // Any other key drops the number, and a lone 0 is none.
        press(&mut a, "5?");
        press(&mut a, "x");
        assert_eq!(press(&mut a, "j"), [Effect::Focus("b".into())]);
        assert_eq!(press(&mut a, "0j"), [Effect::Focus("b".into())]);
        assert_eq!(press(&mut a, "10j"), [Effect::Focus("f".into())]);
        // The same in every part, for the keys that change the agent or the section.
        for kind in [Kind::Agents, Kind::Talk, Kind::Trace] {
            let mut a = App::new(kind, None, true);
            a.update(Update::Status(StatusLine {
                agents: agents(),
                ..StatusLine::default()
            }));
            a.common.focus = Some("a".into());
            assert_eq!(press(&mut a, "2K"), [Effect::Focus("c".into())], "{kind:?}");
            assert_eq!(press(&mut a, "2J"), [Effect::Focus("e".into())], "{kind:?}");
            assert_eq!(press(&mut a, "2#"), [Effect::Focus("f".into())], "{kind:?}");
            assert_eq!(press(&mut a, "4#"), [Effect::Focus("d".into())], "{kind:?}");
        }
    }

    #[test]
    fn a_model_is_shown_by_its_short_name() {
        for (model, shown) in [
            ("claude-opus-5-5", "opus"),
            ("claude-fable-5-2", "fable"),
            ("openai-codex/gpt-6.2-sol:high", "sol"),
            ("gemini-4-neon-xhigh", "neon"),
            ("claude-3-5-sonnet-20241022", "sonnet"),
            // No word after the maker's: the name, less its provider and effort.
            ("opus", "opus"),
            ("openai/gpt-5:low", "gpt-5"),
            ("o3", "o3"),
            ("", ""),
        ] {
            assert_eq!(short(model), shown, "{model}");
        }
        let mut a = status("chat-designer", Work::Idle);
        a.model = Some("claude-fable-5-2".into());
        a.context = Some(55);
        a.unseen = 1;
        assert_eq!(
            text(&agent_rows(&a, 30, 0, false)[0]),
            "● chat-designer 1    fable 55%"
        );
    }

    #[test]
    fn leads_in_a_ring_are_all_still_listed() {
        let a = listing(vec![under("a", "b"), under("b", "a"), under("c", "a")]);
        let mut all = ids(&a);
        all.sort_unstable();
        assert_eq!(all, ["a", "b", "c"]);
    }

    #[test]
    fn the_list_says_where_the_selected_agent_starts() {
        let mut a = app(Kind::Agents);
        a.common.focus = Some("reviewer".into());
        // chief: one row; designer3: one row; reviewer is working, so it starts on row 2 and takes two.
        let (rows, selected) = body(&a.common, 30, 0);
        assert_eq!(selected, Some(2));
        assert!(text(&rows[2].line).contains("reviewer"));
        a.common.focus = None;
        assert_eq!(body(&a.common, 30, 0).1, None);
    }
}
