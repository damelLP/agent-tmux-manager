//! The trace part: one agent's turns, step by step, with tool results opened on request and earlier turns read back
//! past the top.

use super::app::{bottom, Common, Effect, BLUE, BOLD, DIM, GREEN, RED};
use super::feed::{Shown, Stream, Update};
use super::text::{clock, fit, size, wrap};
use atm_core::step::{Step, StepKind};
use atm_protocol::{Ended, TraceLine, TurnStart};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::Frame;
use std::collections::{HashMap, HashSet};

/// The most lines of a tool result shown when it is opened.
const BODY_LINES: usize = 40;

/// The keys of this part alone, first in its help.
pub const HELP: &[(&str, &str)] = &[
    ("j k", "move; past the top reads earlier turns"),
    ("Enter", "open / close a tool result"),
];

#[derive(Debug, Default)]
pub struct Trace {
    pub trace: Vec<TraceLine>,
    /// The selected item of the trace; `None`: follow the newest.
    pub selected: Option<usize>,
    pub open: HashSet<u64>,
    pub bodies: HashMap<u64, String>,
    loading_earlier: bool,
    no_earlier: bool,
    /// Counts the times the trace started over: an answer to a request made before is not for what it shows now.
    generation: u64,
    /// The run the trace is of, as its stream named it: requests name it, and atmd refuses them once it has ended.
    run: Option<String>,
}

impl Trace {
    /// The part now shows another agent: what it held for the last one goes.
    pub fn switched(&mut self) {
        self.trace.clear();
        self.selected = None;
        self.open.clear();
        self.bodies.clear();
        self.loading_earlier = false;
        self.no_earlier = false;
        self.generation += 1;
        self.run = None;
    }

    /// The trace's updates for the agent shown; others are dropped.
    pub fn update(&mut self, c: &Common, update: Update) {
        match update {
            // The trace starts over, perhaps for a new run whose steps reuse the numbers: no body is kept.
            Update::Reset(Stream::Trace(id)) if c.agent() == Some(&id) => {
                self.trace.clear();
                self.selected = None;
                self.open.clear();
                self.bodies.clear();
                self.no_earlier = false;
                self.loading_earlier = false;
                self.generation += 1;
                self.run = None;
            }
            Update::Trace(id, line) if c.agent() == Some(&id) => match line {
                TraceLine::Run(run) => self.run = Some(run),
                TraceLine::Live(_) | TraceLine::End(_) => {}
                line => self.trace.push(line),
            },
            Update::Earlier(id, generation, lines)
                if c.agent() == Some(&id) && generation == self.generation =>
            {
                self.loading_earlier = false;
                if lines.is_empty() {
                    self.no_earlier = true;
                }
                let added = items(&lines).len();
                let mut all = lines;
                all.append(&mut self.trace);
                self.trace = all;
                self.selected = self.selected.map(|s| s + added);
            }
            // Only for a result still open, asked for since the trace last started over: after a new run's reset,
            // its step `n` is another result.
            Update::Body(id, n, generation, body)
                if c.agent() == Some(&id)
                    && generation == self.generation
                    && self.open.contains(&n) =>
            {
                self.bodies.insert(n, body);
            }
            _ => {}
        }
    }

    /// What it shows, for a request to name.
    fn shown(&self) -> Shown {
        Shown {
            generation: self.generation,
            run: self.run.clone(),
        }
    }

    /// Down (`by` > 0) or up: the selected item. Up past the top reads the turn before.
    pub fn scroll_by(&mut self, c: &Common, by: isize) -> Vec<Effect> {
        let count = items(&self.trace).len();
        if count == 0 {
            return self.read_earlier(c);
        }
        let last = count - 1;
        let current = self.selected.unwrap_or(last) as isize;
        let next = match by {
            isize::MIN => 0,
            isize::MAX => last as isize,
            by => current.saturating_add(by),
        };
        if next < 0 {
            self.selected = Some(0);
            return self.read_earlier(c);
        }
        let next = (next as usize).min(last);
        self.selected = (next != last).then_some(next);
        Vec::new()
    }

    /// Asks for the turn before the earliest one held.
    fn read_earlier(&mut self, c: &Common) -> Vec<Effect> {
        let earliest = self.trace.iter().find_map(|l| match l {
            TraceLine::Turn(t) => Some(t.turn),
            _ => None,
        });
        match (c.agent().map(str::to_owned), earliest) {
            (Some(id), Some(turn)) if turn > 1 && !self.loading_earlier && !self.no_earlier => {
                self.loading_earlier = true;
                vec![Effect::Earlier(id, turn, self.shown())]
            }
            _ => Vec::new(),
        }
    }

    /// Enter: opens or closes the selected tool result.
    pub fn open_selected(&mut self, c: &mut Common) -> Vec<Effect> {
        let list = items(&self.trace);
        let at = self.selected.unwrap_or(list.len().saturating_sub(1));
        let step = list.get(at).and_then(|line| match line {
            TraceLine::Step(Step {
                n,
                kind: StepKind::ToolResult { .. },
                ..
            }) => Some(*n),
            _ => None,
        });
        let (Some(n), Some(agent)) = (step, c.agent().map(str::to_owned)) else {
            c.say("Enter opens a tool result; move to one with j/k");
            return Vec::new();
        };
        if !self.open.remove(&n) {
            self.open.insert(n);
            if !self.bodies.contains_key(&n) {
                return vec![Effect::Body(agent, n, self.shown())];
            }
        }
        Vec::new()
    }

    /// The trace in `area`. Following: the newest at the bottom. A selection: kept in view, a third of the way down.
    pub fn draw(&self, c: &Common, frame: &mut Frame, area: Rect) {
        let rows = self.body(c, area.width as usize);
        let scroll = match self.selected {
            None => 0,
            Some(item) => {
                let first = rows.iter().position(|(i, _)| *i == Some(item)).unwrap_or(0);
                let height = area.height as usize;
                let top = first.saturating_sub(height / 3);
                rows.len().saturating_sub(top + height)
            }
        };
        bottom(
            frame,
            area,
            rows.into_iter().map(|(_, l)| l).collect(),
            scroll,
        );
    }

    /// Each item's rows, and which item each row belongs to.
    pub fn body(&self, c: &Common, width_: usize) -> Vec<(Option<usize>, Line<'static>)> {
        let Some(agent) = c.agent() else {
            return vec![(None, Line::styled(fit("No agent selected.", width_), DIM))];
        };
        let list = items(&self.trace);
        if list.is_empty() {
            return vec![(
                None,
                Line::styled(fit(&format!("{agent} has no turn yet."), width_), DIM),
            )];
        }
        let mut rows = Vec::new();
        let earliest = list.iter().find_map(|l| match l {
            TraceLine::Turn(t) => Some(t.turn),
            _ => None,
        });
        if earliest.is_some_and(|t| t > 1) && !self.no_earlier {
            let text = if self.loading_earlier {
                "reading earlier turns…"
            } else {
                "↑ earlier turns: k past the top"
            };
            rows.push((None, Line::styled(fit(text, width_), DIM)));
        }
        // Each call's words, for a result that does not come right after its call (calls run together).
        let calls: HashMap<u64, String> = list
            .iter()
            .filter_map(|line| match line {
                TraceLine::Step(Step {
                    n,
                    kind: StepKind::ToolCall { tool, label },
                    ..
                }) => Some((*n, format!("{tool} {label}"))),
                _ => None,
            })
            .collect();
        let mut previous = None;
        for (at, line) in list.into_iter().enumerate() {
            let selected = self.selected == Some(at);
            let mark = |style: Style| {
                if selected {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style
                }
            };
            let mut push =
                |text: String, style: Style| rows.push((Some(at), Line::styled(text, mark(style))));
            match line {
                TraceLine::Turn(TurnStart {
                    turn,
                    at: when,
                    message,
                    from,
                    schedule,
                }) => {
                    // A firing is its schedule's, not its setter's.
                    let from = match schedule {
                        Some(s) => Some(format!("schedule {s}")),
                        None => from.as_ref().map(|f| f.to_string()),
                    };
                    let by = match (from, message) {
                        (Some(f), Some(m)) => format!(" · {f} {m}"),
                        (Some(f), None) => format!(" · {f}"),
                        _ => String::new(),
                    };
                    push(
                        fit(&format!("── turn {turn}{by} · {} ──", clock(*when)), width_),
                        DIM.patch(BOLD),
                    );
                }
                TraceLine::Step(step) => match &step.kind {
                    StepKind::Thinking { text } => {
                        for row in wrap(text, width_) {
                            push(row, DIM);
                        }
                    }
                    StepKind::Text { text } => {
                        for row in wrap(text, width_) {
                            push(row, Style::new());
                        }
                    }
                    StepKind::ToolCall { tool, label } => {
                        for (i, row) in wrap(&format!("{tool} {label}"), width_.saturating_sub(2))
                            .into_iter()
                            .enumerate()
                        {
                            let lead = if i == 0 { "▸ " } else { "  " };
                            push(format!("{lead}{row}"), BLUE);
                        }
                    }
                    StepKind::ToolResult {
                        call,
                        ok,
                        size: bytes,
                    } => {
                        let opened = self.open.contains(&step.n);
                        let sign = if *ok { "✓" } else { "✗" };
                        let arrow = if opened { "▾" } else { "▸" };
                        let of = call
                            .filter(|call| previous != Some(*call))
                            .and_then(|call| calls.get(&call))
                            .map_or(String::new(), |words| format!(" {words}"));
                        push(
                            fit(&format!("  {sign} {} {arrow}{of}", size(*bytes)), width_),
                            if *ok { GREEN } else { RED },
                        );
                        if opened {
                            match self.bodies.get(&step.n) {
                                Some(body) => {
                                    let all: Vec<String> = body
                                        .lines()
                                        .flat_map(|l| wrap(l, width_.saturating_sub(4)))
                                        .collect();
                                    for row in all.iter().take(BODY_LINES) {
                                        push(format!("    {row}"), DIM);
                                    }
                                    if all.len() > BODY_LINES {
                                        push(
                                            fit(
                                                &format!(
                                                    "    … {} more rows",
                                                    all.len() - BODY_LINES
                                                ),
                                                width_,
                                            ),
                                            DIM,
                                        );
                                    }
                                }
                                None => push("    reading…".into(), DIM),
                            }
                        }
                    }
                },
                TraceLine::Ended(end) => {
                    let (text, style) = match &end.how {
                        Ended::Answered => ("■ turn ended".to_owned(), DIM),
                        Ended::Interrupted { by } => (format!("■ interrupted by {by}"), RED),
                        Ended::Error { why } => (format!("■ ended in an error: {why}"), RED),
                        Ended::Stopped => ("■ the agent stopped".to_owned(), RED),
                    };
                    for row in wrap(&format!("{text} · {}", clock(end.at)), width_) {
                        push(row, style);
                    }
                }
                TraceLine::Cut { turn, left_out } => {
                    let text = format!(
                        "… {left_out} earlier lines of turn {turn} left out · atm trace {agent} --before {} reads it alone",
                        turn + 1
                    );
                    for row in wrap(&text, width_) {
                        push(row, DIM);
                    }
                }
                TraceLine::Run(_) | TraceLine::Live(_) | TraceLine::End(_) => {}
            }
            previous = match line {
                TraceLine::Step(step) => Some(step.n),
                _ => None,
            };
        }
        rows
    }
}

/// The trace's selectable items: every line but the markers.
fn items(lines: &[TraceLine]) -> Vec<&TraceLine> {
    lines
        .iter()
        .filter(|l| {
            !matches!(
                l,
                TraceLine::Run(_) | TraceLine::Live(_) | TraceLine::End(_)
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    fn shown(generation: u64, run: Option<&str>) -> Shown {
        Shown {
            generation,
            run: run.map(str::to_owned),
        }
    }
    use super::*;
    use crate::chat::app::{App, Kind, Part};
    use crate::chat::fixtures::{app, key, text};
    use crate::chat::text::width;
    use atm_protocol::TurnEnd;
    use ratatui::crossterm::event::KeyCode;

    fn trace(a: &App) -> &Trace {
        let Part::Trace(t) = &a.part else {
            panic!("not a trace part")
        };
        t
    }

    fn set(a: &mut App, lines: Vec<TraceLine>) {
        if let Part::Trace(t) = &mut a.part {
            t.trace = lines;
        }
    }

    #[test]
    fn trace_draws_in_30_columns() {
        let mut t = app(Kind::Trace);
        set(
            &mut t,
            vec![
                TraceLine::Turn(TurnStart {
                    turn: 2,
                    at: 0,
                    message: Some("m17".into()),
                    from: Some("@ada".parse().unwrap()),
                    schedule: None,
                }),
                TraceLine::Step(Step {
                    n: 1,
                    turn: 2,
                    kind: StepKind::Thinking {
                        text: "PR 13 builds on the 0042 migration. Check it applies.".into(),
                    },
                }),
                TraceLine::Step(Step {
                    n: 2,
                    turn: 2,
                    kind: StepKind::ToolCall {
                        tool: "Read".into(),
                        label: "0042_migration.sql".into(),
                    },
                }),
                TraceLine::Step(Step {
                    n: 3,
                    turn: 2,
                    kind: StepKind::ToolResult {
                        call: Some(2),
                        ok: true,
                        size: 2048,
                    },
                }),
                TraceLine::Ended(TurnEnd {
                    turn: 2,
                    at: 0,
                    how: Ended::Interrupted {
                        by: "@ada".parse().unwrap(),
                    },
                    usage: None,
                }),
            ],
        );
        let rows: Vec<String> = trace(&t)
            .body(&t.common, 30)
            .iter()
            .map(|(_, l)| text(l))
            .collect();
        for row in &rows {
            assert!(width(row) <= 30, "'{row}'");
        }
        assert!(
            rows.iter().any(|r| r.starts_with("▸ Read 0042")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|r| r.contains("✓ 2.0 KB ▸")), "{rows:?}");
        assert!(
            rows.iter().any(|r| r.starts_with("■ interrupted by @ada")),
            "{rows:?}"
        );
        assert!(
            rows.first().is_some_and(|r| r.contains("earlier turns")),
            "{rows:?}"
        );
    }

    #[test]
    fn a_turn_whose_start_is_left_out_says_how_to_read_it() {
        let mut t = app(Kind::Trace);
        set(
            &mut t,
            vec![
                TraceLine::Cut {
                    turn: 4,
                    left_out: 120,
                },
                TraceLine::Step(Step {
                    n: 121,
                    turn: 4,
                    kind: StepKind::ToolCall {
                        tool: "Bash".into(),
                        label: "ls".into(),
                    },
                }),
            ],
        );
        let rows: Vec<String> = trace(&t)
            .body(&t.common, 200)
            .iter()
            .map(|(_, l)| text(l))
            .collect();
        assert_eq!(
            rows,
            [
                "… 120 earlier lines of turn 4 left out · atm trace chief --before 5 reads it alone",
                "▸ Bash ls",
            ]
        );
    }

    #[test]
    fn a_result_away_from_its_call_names_it() {
        let mut t = app(Kind::Trace);
        let step = |n, kind| TraceLine::Step(Step { n, turn: 1, kind });
        let call = |label: &str| StepKind::ToolCall {
            tool: "Bash".into(),
            label: label.into(),
        };
        let result = |call, ok| StepKind::ToolResult {
            call: Some(call),
            ok,
            size: 1,
        };
        set(
            &mut t,
            vec![
                step(1, call("echo one")),
                step(2, result(1, true)),
                step(3, call("echo two")),
                step(4, call("echo three")),
                step(5, result(3, true)),
                step(6, result(4, false)),
            ],
        );
        let rows: Vec<String> = trace(&t)
            .body(&t.common, 40)
            .iter()
            .map(|(_, l)| text(l))
            .collect();
        assert_eq!(
            rows,
            [
                "▸ Bash echo one",
                "  ✓ 1 B ▸",
                "▸ Bash echo two",
                "▸ Bash echo three",
                "  ✓ 1 B ▸ Bash echo two",
                "  ✗ 1 B ▸ Bash echo three",
            ]
        );
    }

    #[test]
    fn trace_opens_a_result_and_reads_back_past_the_top() {
        let mut t = app(Kind::Trace);
        set(
            &mut t,
            vec![
                TraceLine::Turn(TurnStart {
                    turn: 2,
                    at: 0,
                    message: None,
                    from: None,
                    schedule: None,
                }),
                TraceLine::Step(Step {
                    n: 3,
                    turn: 2,
                    kind: StepKind::ToolResult {
                        call: None,
                        ok: true,
                        size: 9,
                    },
                }),
            ],
        );
        // Following: Enter acts on the newest item, the result.
        assert_eq!(
            t.key(key(KeyCode::Enter)),
            [Effect::Body("chief".into(), 3, shown(0, None))]
        );
        t.update(Update::Body("chief".into(), 3, 0, "line one".into()));
        assert!(trace(&t)
            .body(&t.common, 30)
            .iter()
            .any(|(_, l)| text(l).contains("line one")));
        assert!(
            t.key(key(KeyCode::Enter)).is_empty(),
            "closing needs no fetch"
        );
        assert!(!trace(&t).open.contains(&3));
        // Up past the top asks for turn 1, once.
        t.key(key(KeyCode::Char('k')));
        assert_eq!(
            t.key(key(KeyCode::Char('k'))),
            [Effect::Earlier("chief".into(), 2, shown(0, None))]
        );
        assert!(t.key(key(KeyCode::Char('k'))).is_empty());
        t.update(Update::Earlier(
            "chief".into(),
            0,
            vec![TraceLine::Turn(TurnStart {
                turn: 1,
                at: 0,
                message: None,
                from: None,
                schedule: None,
            })],
        ));
        assert!(matches!(
            trace(&t).trace.first(),
            Some(TraceLine::Turn(TurnStart { turn: 1, .. }))
        ));
        assert_eq!(
            trace(&t).selected,
            Some(1),
            "the selection stays on the same item"
        );
    }

    #[test]
    fn a_new_run_shows_no_result_of_the_last_one() {
        use crate::chat::feed::Stream;
        let result = |n| {
            TraceLine::Step(Step {
                n,
                turn: 1,
                kind: StepKind::ToolResult {
                    call: None,
                    ok: true,
                    size: 9,
                },
            })
        };
        let turn = TraceLine::Turn(TurnStart {
            turn: 1,
            at: 0,
            message: None,
            from: None,
            schedule: None,
        });
        let mut t = app(Kind::Trace);
        set(&mut t, vec![turn.clone(), result(2)]);
        assert_eq!(
            t.key(key(KeyCode::Enter)),
            [Effect::Body("chief".into(), 2, shown(0, None))]
        );
        t.update(Update::Body("chief".into(), 2, 0, "old run".into()));
        // A second result opened, its body still on its way.
        set(&mut t, vec![turn.clone(), result(2), result(4)]);
        assert_eq!(
            t.key(key(KeyCode::Enter)),
            [Effect::Body("chief".into(), 4, shown(0, None))]
        );
        // chief is stopped and started again: its trace starts over, numbering from 1, naming its run first.
        t.update(Update::Reset(Stream::Trace("chief".into())));
        t.update(Update::Trace("chief".into(), TraceLine::Run("7.70".into())));
        for line in [turn.clone(), result(2), result(4)] {
            t.update(Update::Trace("chief".into(), line));
        }
        assert!(
            trace(&t).bodies.is_empty(),
            "nothing kept from the last run"
        );
        // The new run's step 4 opened before the old run's answer for step 4 comes: that answer is not its body.
        assert_eq!(
            t.key(key(KeyCode::Enter)),
            [Effect::Body("chief".into(), 4, shown(1, Some("7.70")))]
        );
        t.update(Update::Body("chief".into(), 4, 0, "old run, late".into()));
        assert!(trace(&t).bodies.is_empty(), "the old run's step 4");
        t.update(Update::Body("chief".into(), 4, 1, "new run".into()));
        assert_eq!(
            trace(&t).bodies.get(&4).map(String::as_str),
            Some("new run")
        );
        // Nor is an earlier turn asked for before the reset.
        t.update(Update::Earlier("chief".into(), 0, vec![turn]));
        assert_eq!(trace(&t).trace.len(), 3, "the old run's turn is not added");
        // Opening the new run's step 2 asks for its body again.
        t.key(key(KeyCode::Char('k')));
        assert_eq!(
            t.key(key(KeyCode::Enter)),
            [Effect::Body("chief".into(), 2, shown(1, Some("7.70")))]
        );
    }
}
