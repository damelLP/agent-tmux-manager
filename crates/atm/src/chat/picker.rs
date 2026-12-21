//! `a` on an agent: a popup lists the skills and MCP servers its seat can be given, he ticks them, and the lists
//! that changed are saved to the seat. It only chooses: nothing is installed here, and the rows are atmd's.

use super::choices::{popup, refused, NO_ANSWER};
use super::feed::Update;
use super::text::{fit, width, wrap};
use super::tmux::{Launch, Tmux};
use crate::client::{self, CallError};
use atm_core::id::SeatName;
use atm_protocol::{ChoiceKind, ChoiceSource, SeatChoice, SeatChoicesResult};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{DefaultTerminal, Frame};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::io;
use std::ops::Not;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// Each socket read or write of a request waits at most 10 s. It is no limit on the whole request.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// The most columns the popup asks for, its border included.
const MAX_COLUMNS: usize = 100;
/// The lines that are always there: the filter, a gap, the rule, two for the row in full, two for what its
/// source means, and the keys.
const FIXED_LINES: usize = 8;
const KEYS: &str = "j k move · Space tick · / filter · Enter save · Esc cancel";
/// The two groups in the order drawn: the kind, its heading, and the seat's field as `seat.update` names it.
const GROUPS: [(ChoiceKind, &str, &str); 2] = [
    (ChoiceKind::Skill, "SKILLS", "skills"),
    (ChoiceKind::Mcp, "MCP SERVERS", "mcps"),
];

/// What the popup's program is handed, in its private file: the seat's harness and the rows to tick.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(super) struct Offer {
    harness: Option<String>,
    rows: Vec<SeatChoice>,
}

/// What the popup's program hands back in the same file: the rows he changed, and nothing else.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Answer {
    toggled: Vec<Toggle>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Toggle {
    kind: ChoiceKind,
    name: String,
}

impl Answer {
    /// The answer in `text`, when it has the one shape the popup's program writes: an object whose `toggled`
    /// entries are all objects. It is read as a JSON value first, since the derived decoders also take an
    /// array for a struct, field by field, and there no unknown field can be refused. The value is only that
    /// check: it keeps the last of a key written twice and drops the others unseen, so the answer is decoded
    /// from the text itself, where a field given twice is an error.
    fn read(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let toggled = value.as_object()?.get("toggled")?.as_array()?;
        if !toggled.iter().all(serde_json::Value::is_object) {
            return None;
        }
        serde_json::from_str(text).ok()
    }
}

impl Offer {
    /// The skill rows and then the MCP rows, each in the order given; rows of any other kind are left out.
    fn new(harness: Option<String>, rows: Vec<SeatChoice>) -> Self {
        let of = |kind| rows.iter().filter(move |row| row.kind == kind).cloned();
        let rows = GROUPS.iter().flat_map(|(kind, ..)| of(*kind)).collect();
        Self { harness, rows }
    }
}

/// Lists the seat's skills and MCP servers, lets him tick them in a popup, and saves the lists that changed:
/// all off the drawing thread.
pub fn start(
    socket: PathBuf,
    tmux: Tmux,
    launch: Launch,
    seat: SeatName,
    tx: Sender<Update>,
) -> io::Result<()> {
    let folder = super::scratch::folder().map_err(io::Error::other)?;
    std::thread::Builder::new()
        .name("seat picker".into())
        .spawn(move || {
            let result = choose(
                &seat,
                |method, params| client::call(&socket, method, params, CALL_WAIT),
                |title, offer| popup(folder, &tmux, &launch, title, offer, size(title, offer)),
            );
            let _ = tx.send(Update::SeatChosen(result));
        })
        .map(drop)
}

/// What to say once the picker has closed: what was saved to `seat`, nothing when nothing changed, or why not.
/// Every request names `seat`, whatever the chat shows by then.
fn choose(
    seat: &SeatName,
    mut call: impl FnMut(&'static str, serde_json::Value) -> Result<serde_json::Value, CallError>,
    popup: impl FnOnce(&str, &Offer) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let mut list = || {
        let reply = call("seat.choices", json!({ "name": seat })).map_err(|e| refused(seat, e))?;
        serde_json::from_value::<SeatChoicesResult>(reply)
            .map_err(|e| format!("cannot read atmd's choices reply: {e}"))
    };
    let listed = list()?;
    let title = match &listed.harness {
        Some(harness) => format!("Skills and MCP servers: {seat} ({harness})"),
        None => format!("Skills and MCP servers: {seat}"),
    };
    let offer = Offer::new(listed.harness, listed.rows);
    if offer.rows.is_empty() {
        return Err(format!("no skills or MCP servers are listed for {seat}"));
    }
    let Some(answer) = popup(&title, &offer)? else {
        return Ok(None);
    };
    // The answer file is not trusted: it may only name rows that were offered and that Space can tick. (tmux
    // reports success without opening a popup over another one: the offer is still in the file.)
    let changed = Answer::read(&answer)
        .and_then(|answer| changed(&offer.rows, &answer.toggled))
        .ok_or(NO_ANSWER)?;
    if changed.is_empty() {
        return Ok(None);
    }
    // A whole list is written, built from the rows he was shown: it is saved only if the seat file still
    // holds that list. Someone else may have changed the seat while the popup was open, and saving over
    // that would drop what they added and bring back what they removed. A list he does not save is not
    // written, so it is not compared.
    let now = list()?.rows;
    let mut patch = serde_json::Map::new();
    patch.insert("name".into(), json!(seat));
    for (kind, _, field) in GROUPS {
        if let Some(names) = saved(&offer.rows, &changed, kind) {
            if held(&now, kind) != held(&offer.rows, kind) {
                return Err(format!(
                    "{seat} changed while the picker was open: open it again"
                ));
            }
            patch.insert(field.into(), json!(names));
        }
    }
    call("seat.update", patch.into()).map_err(|e| refused(seat, e))?;
    let delta = delta(&offer.rows, &changed);
    Ok(Some(format!("saved for next start: {seat} {delta}")))
}

/// True for a row Space ticks and unticks: one of atm's library, or a name the seat file holds that is found
/// in no atm folder. The seat's own and the every-seat rows are always on; a harness row is not atm's to give.
fn tickable(row: &SeatChoice) -> bool {
    matches!(row.source, ChoiceSource::Library | ChoiceSource::Missing)
}

/// The names the seat file holds for `kind`, as `rows` tell it: a row is current when its name is in that
/// list.
fn held(rows: &[SeatChoice], kind: ChoiceKind) -> BTreeSet<&str> {
    let current = |row: &&SeatChoice| row.kind == kind && row.current;
    rows.iter()
        .filter(current)
        .map(|row| row.name.as_str())
        .collect()
}

/// The rows these toggles change, by their place in `rows`. None when one names no row that Space can tick.
fn changed(rows: &[SeatChoice], toggled: &[Toggle]) -> Option<BTreeSet<usize>> {
    let row = |toggle: &Toggle| {
        rows.iter()
            .position(|row| row.kind == toggle.kind && row.name == toggle.name && tickable(row))
    };
    toggled.iter().map(row).collect()
}

/// The list to save for `kind`, when one of its rows changed: every name the seat file held that he did not
/// untick, then the names he ticked. What he did not touch stays as it was.
fn saved(rows: &[SeatChoice], changed: &BTreeSet<usize>, kind: ChoiceKind) -> Option<Vec<String>> {
    let of_kind = || rows.iter().enumerate().filter(|(_, row)| row.kind == kind);
    if !of_kind().any(|(i, _)| changed.contains(&i)) {
        return None;
    }
    // A name goes in once. atmd lists one row for a name among a kind's seat, default and library entries
    // (the seat's own over the default over the library) and a missing row only for a name in none of them,
    // so no two rows that count here share a name: a name he unticked is not kept by another row. Only a
    // harness row repeats a name, and it is never current and cannot be ticked.
    let mut names: Vec<String> = Vec::new();
    for held in [true, false] {
        for (i, row) in of_kind() {
            if row.current == held && changed.contains(&i) != held && !names.contains(&row.name) {
                names.push(row.name.clone());
            }
        }
    }
    Some(names)
}

/// The change in a few words: the names ticked, then the names unticked, each in the list's order.
fn delta(rows: &[SeatChoice], changed: &BTreeSet<usize>) -> String {
    let names = |sign: char, held: bool| {
        rows.iter()
            .enumerate()
            .filter(move |(i, row)| row.current == held && changed.contains(i))
            .map(move |(_, row)| format!("{sign}{}", fit(&row.name, usize::MAX)))
    };
    let words: Vec<String> = names('+', false).chain(names('−', true)).collect();
    words.join(" ")
}

/// The word for where a row comes from; a harness row carries the name atmd gave the seat's harness.
fn word(source: ChoiceSource, harness: Option<&str>) -> &str {
    match source {
        ChoiceSource::Seat => "seat's own",
        ChoiceSource::Default => "every seat",
        ChoiceSource::Library => "atm",
        ChoiceSource::Harness => harness.unwrap_or("harness"),
        ChoiceSource::Missing => "missing",
    }
}

/// The columns the widest name and the widest source word take.
fn columns(offer: &Offer) -> (usize, usize) {
    let widest =
        |text: &dyn Fn(&SeatChoice) -> usize| offer.rows.iter().map(text).max().unwrap_or(0);
    (
        widest(&|row| width(&fit(&row.name, usize::MAX))),
        widest(&|row| width(word(row.source, offer.harness.as_deref()))),
    )
}

/// The popup's size in cells for `offer` under `title`, its border included. tmux clamps it to the client.
fn size(title: &str, offer: &Offer) -> (u16, u16) {
    let (names, sources) = columns(offer);
    let descriptions = offer.rows.iter().map(|row| &row.description);
    let description = descriptions
        .map(|text| width(&fit(text, usize::MAX)))
        .max()
        .unwrap_or(0);
    // A row, or the keys, between a margin on each side; tmux keeps two cells of border on each side of the
    // title and its two spaces, or cuts the title short.
    let row = 4 + names + 2 + description + 2 + sources;
    let inside = (row.max(width(KEYS)) + 2).max(width(title) + 4);
    let groups = GROUPS
        .iter()
        .filter(|(kind, ..)| offer.rows.iter().any(|row| row.kind == *kind))
        .count();
    // Its heading for each group and a line between two groups, then the lines that are always there.
    let lines = offer.rows.len() + groups + groups.saturating_sub(1) + FIXED_LINES;
    let cells = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
    (cells((inside + 2).min(MAX_COLUMNS)), cells(lines + 2))
}

/// `text` wrapped over at most two lines of `max` columns; the second ends in `…` when there is more.
fn two(text: &str, max: usize) -> impl Iterator<Item = String> {
    let mut rows = wrap(text, max).into_iter();
    let first = rows.next();
    let rest = rows.collect::<Vec<_>>().join(" ");
    let second = (!rest.is_empty()).then(|| fit(&rest, max));
    first.into_iter().chain(second)
}

/// The hidden `atm chat choose` command's list for an [`Offer`]: the answer to write back, or none when the
/// popup closed with nothing to save.
pub(super) fn pick(term: &mut DefaultTerminal, offer: Offer) -> io::Result<Option<String>> {
    let mut ticks = Ticks::new(offer);
    loop {
        term.draw(|frame| ticks.draw(frame))?;
        match ticks.input(event::read()?) {
            Input::Continue => (),
            Input::Cancel => return Ok(None),
            Input::Save(toggled) => {
                return Ok(Some(serde_json::to_string(&Answer { toggled })?));
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Continue,
    Cancel,
    Save(Vec<Toggle>),
}

/// What is offered and which of its rows are ticked, the row the keys are on among those the filter shows,
/// the first list line in view, the filter, and the answer to the key just pressed.
struct Ticks {
    offer: Offer,
    on: BTreeSet<usize>,
    at: usize,
    top: usize,
    query: String,
    typing: bool,
    note: String,
}

impl Ticks {
    fn new(offer: Offer) -> Self {
        // The file's rows are grouped again, and its harness name is drawn as text.
        let harness = offer.harness.map(|name| fit(&name, usize::MAX));
        let offer = Offer::new(harness, offer.rows);
        let ticked = |(i, row): (usize, &SeatChoice)| (tickable(row) && row.current).then_some(i);
        let on = offer.rows.iter().enumerate().filter_map(ticked).collect();
        Self {
            offer,
            on,
            at: 0,
            top: 0,
            query: String::new(),
            typing: false,
            note: String::new(),
        }
    }

    fn word(&self, source: ChoiceSource) -> &str {
        word(source, self.offer.harness.as_deref())
    }

    /// What a row's source means for this seat.
    fn meaning(&self, source: ChoiceSource) -> String {
        match source {
            ChoiceSource::Seat => "lives in this seat's own folder; always on for this seat".into(),
            ChoiceSource::Default => "every seat gets this one; it is not chosen per seat".into(),
            ChoiceSource::Library => "in atm's own library".into(),
            ChoiceSource::Harness => format!(
                "installed in {}; atm cannot give it to a seat yet",
                self.word(source)
            ),
            ChoiceSource::Missing => {
                "named in the seat file but in no atm folder; the seat cannot start \
                                      until the name is dropped"
                    .into()
            }
        }
    }

    /// The rows the filter shows, by their place in the offer: those whose name, description or source word
    /// holds the filter's text, whatever its case.
    fn shown(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        let holds = |text: &str| text.to_lowercase().contains(&query);
        let matches = |row: &SeatChoice| {
            holds(&row.name) || holds(&row.description) || holds(self.word(row.source))
        };
        let rows = self.offer.rows.iter().enumerate();
        rows.filter(|(_, row)| matches(row))
            .map(|(i, _)| i)
            .collect()
    }

    /// The rows whose tick is not what the seat file says.
    fn changed(&self) -> BTreeSet<usize> {
        let rows = self.offer.rows.iter().enumerate();
        rows.filter(|(i, row)| tickable(row) && self.on.contains(i) != row.current)
            .map(|(i, _)| i)
            .collect()
    }

    fn input(&mut self, event: Event) -> Input {
        let Event::Key(key) = event else {
            return Input::Continue;
        };
        // Esc is the way out whatever is held with it, as in the model's list; no other key is.
        let held = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if key.kind == KeyEventKind::Release || (held && key.code != KeyCode::Esc) {
            return Input::Continue;
        }
        self.note.clear();
        if self.typing {
            match key.code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.query.clear();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) => {
                    self.query.push(c);
                    self.at = 0;
                }
                _ => (),
            }
            return Input::Continue;
        }
        let last = self.shown().len().saturating_sub(1);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.at = (self.at + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.at = self.at.min(last).saturating_sub(1),
            KeyCode::Char('g') => self.at = 0,
            KeyCode::Char('G') => self.at = last,
            KeyCode::Char(' ') => self.tick(),
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Enter => return self.save(),
            KeyCode::Esc if !self.query.is_empty() => self.query.clear(),
            KeyCode::Esc | KeyCode::Char('q') => return Input::Cancel,
            _ => (),
        }
        Input::Continue
    }

    /// Space: ticks or unticks the row the keys are on, or says why that row stays as it is.
    fn tick(&mut self) {
        let Some(i) = self.shown().get(self.at).copied() else {
            return;
        };
        let Some(source) = self.offer.rows.get(i).map(|row| row.source) else {
            return;
        };
        match source {
            ChoiceSource::Seat => self.note = "this seat's own: always on".into(),
            ChoiceSource::Default => self.note = "every seat gets this one".into(),
            ChoiceSource::Harness => self.note = self.meaning(source),
            ChoiceSource::Library | ChoiceSource::Missing => {
                if !self.on.remove(&i) {
                    self.on.insert(i);
                }
            }
        }
    }

    /// Enter: the rows he changed, when there are any and atmd would take them. It refuses a list that still
    /// names something found nowhere, so the keys go to that row and the last line says what to do.
    fn save(&mut self) -> Input {
        let changed = self.changed();
        if changed.is_empty() {
            return Input::Cancel;
        }
        let rows = self.offer.rows.iter().enumerate();
        let mut missing =
            rows.filter(|(i, row)| row.source == ChoiceSource::Missing && self.on.contains(i));
        if let Some((i, row)) = missing.next() {
            self.note = format!(
                "{} is installed nowhere: untick it to save",
                fit(&row.name, usize::MAX)
            );
            // With no filter every row is shown, each at its own place.
            self.query.clear();
            self.at = i;
            return Input::Continue;
        }
        let rows = self.offer.rows.iter().enumerate();
        let toggled = rows
            .filter(|(i, _)| changed.contains(i))
            .map(|(_, row)| Toggle {
                kind: row.kind,
                name: row.name.clone(),
            })
            .collect();
        Input::Save(toggled)
    }

    /// The filter and the count; the rows under their headings; then, under a rule, the row the keys are on in
    /// full, what its source means, and the keys or the answer to the last one. In the terminal's own look.
    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let (columns, height) = (usize::from(area.width), usize::from(area.height));
        let inner = columns.saturating_sub(2);
        let space = height.saturating_sub(FIXED_LINES).max(1);
        let (plain, dim) = (Style::new(), Style::new().add_modifier(Modifier::DIM));
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let margin = |text: String, style: Style| Line::styled(format!(" {text}"), style);
        let shown = self.shown();
        self.at = self.at.min(shown.len().saturating_sub(1));
        let changed = self.changed();

        let count = match changed.len() {
            0 => format!("{} on", self.on.len()),
            n => format!("{} on · {n} changed", self.on.len()),
        };
        let count = fit(&count, inner);
        let (filter, look) = match (self.typing, self.query.is_empty()) {
            (true, _) => (format!("/{}█", self.query), plain),
            (false, true) => ("/ to filter".to_owned(), dim),
            (false, false) => (format!("/{}", self.query), plain),
        };
        let filter = fit(&filter, inner.saturating_sub(width(&count) + 1));
        let gap = inner.saturating_sub(width(&filter) + width(&count));
        let mut lines = vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(filter, look),
                Span::raw(" ".repeat(gap)),
                Span::styled(count, dim),
            ]),
            Line::default(),
        ];

        // The list: a heading where a group starts, a line between two groups.
        let widths = self::columns(&self.offer);
        let (mut list, mut here, mut group) = (Vec::new(), 0, None);
        for (n, i) in shown.iter().enumerate() {
            let Some(row) = self.offer.rows.get(*i) else {
                continue;
            };
            if group != Some(row.kind) {
                if group.is_some() {
                    list.push(Line::default());
                }
                let heading = GROUPS.iter().find(|(kind, ..)| *kind == row.kind);
                let heading = heading.map_or("", |(_, heading, _)| heading);
                list.push(margin(fit(heading, inner), bold));
                group = Some(row.kind);
            }
            if n == self.at {
                here = list.len();
            }
            let look = Look {
                here: n == self.at,
                on: self.on.contains(i),
                changed: changed.contains(i),
            };
            list.push(self.line(row, look, inner, widths));
        }
        if shown.is_empty() {
            let nothing = format!("nothing matches “{}”", self.query);
            list.push(margin(fit(&nothing, inner), dim));
        }
        // As much of the list as fits, with the keys' row in view and the line above it: a group's first row
        // keeps its heading.
        self.top = self.top.min(list.len().saturating_sub(space));
        self.top = self.top.min(here.saturating_sub(1));
        if here >= self.top + space {
            self.top = (here + 1).saturating_sub(space);
        }
        lines.extend(list.into_iter().skip(self.top).take(space));
        lines.resize(2 + space, Line::default());

        lines.push(margin("─".repeat(inner), dim));
        if let Some(row) = shown.get(self.at).and_then(|i| self.offer.rows.get(*i)) {
            let full = match fit(&row.description, usize::MAX) {
                description if description.is_empty() => row.name.clone(),
                description => format!("{}: {description}", row.name),
            };
            lines.extend(two(&full, inner).map(|text| margin(text, plain)));
            let meaning = self.meaning(row.source);
            lines.extend(two(&meaning, inner).map(|text| margin(text, dim)));
        }
        lines.resize(2 + space + 5, Line::default());
        let (last, look) = if !self.note.is_empty() {
            (self.note.clone(), bold)
        } else if !changed.is_empty() {
            let delta = delta(&self.offer.rows, &changed);
            (format!("Enter saves: {delta}"), bold)
        } else {
            (KEYS.to_owned(), dim)
        };
        lines.push(margin(fit(&last, inner), look));
        frame.render_widget(Paragraph::new(lines), area);
    }

    /// One row between the margins: its mark, its name, as much of its description as fits, and its source
    /// word at the right. A narrow popup loses the description first, then the source word.
    fn line(
        &self,
        row: &SeatChoice,
        look: Look,
        inner: usize,
        (names, sources): (usize, usize),
    ) -> Line<'static> {
        let mark = match row.source {
            ChoiceSource::Seat | ChoiceSource::Default => "[=]",
            ChoiceSource::Harness => "[-]",
            ChoiceSource::Library if look.on => "[x]",
            ChoiceSource::Missing if look.on => "[!]",
            ChoiceSource::Library | ChoiceSource::Missing => "[ ]",
        };
        // The row the keys are on is reversed and nothing else; elsewhere what cannot be chosen is dim, a
        // name is bold, and one he changed is underlined.
        let base = match look.here {
            true => Style::new().add_modifier(Modifier::REVERSED),
            false => Style::new(),
        };
        let dim = |dim: bool| match dim && !look.here {
            true => base.add_modifier(Modifier::DIM),
            false => base,
        };
        let harness = row.source == ChoiceSource::Harness;
        let name_look = match (harness && !look.here, look.changed && !look.here) {
            (true, _) => dim(true),
            (false, true) => base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            (false, false) => base.add_modifier(Modifier::BOLD),
        };
        let name = fit(&row.name, inner.saturating_sub(4));
        let source = self.word(row.source);
        let before = 4 + names + 2;
        let mut used = 4 + width(&name);
        let mut spans = vec![
            Span::raw(" "),
            Span::styled(format!("{mark} "), dim(tickable(row).not())),
            Span::styled(name, name_look),
        ];
        if inner >= before + sources {
            let room = inner - before - sources;
            let description = match room.saturating_sub(2) {
                room if room > 8 => fit(&row.description, room),
                _ => String::new(),
            };
            let after = room - width(&description).min(room);
            spans.extend([
                Span::styled(" ".repeat(before.saturating_sub(used)), base),
                Span::styled(
                    description,
                    dim(harness || row.source == ChoiceSource::Missing),
                ),
                Span::styled(" ".repeat(after), base),
                Span::styled(format!("{source:<sources$}"), dim(true)),
            ]);
            used = inner;
        }
        spans.push(Span::styled(" ".repeat(inner.saturating_sub(used)), base));
        Line::from(spans)
    }
}

/// How a row is drawn: the keys are on it, it is ticked, he changed it.
#[derive(Clone, Copy)]
struct Look {
    here: bool,
    on: bool,
    changed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_protocol::{code, SeatUpdateParams, WireError};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::KeyEvent;
    use ratatui::style::Color;
    use ratatui::Terminal;
    use std::cell::RefCell;
    use ChoiceKind::{Mcp, Skill};
    use ChoiceSource::{Harness, Library, Missing, Seat};

    type Calls = RefCell<Vec<(&'static str, serde_json::Value)>>;

    fn row(
        kind: ChoiceKind,
        name: &str,
        description: &str,
        source: ChoiceSource,
        current: bool,
    ) -> SeatChoice {
        SeatChoice {
            kind,
            name: name.into(),
            description: description.into(),
            source,
            current,
        }
    }

    /// What atmd lists for a Claude seat whose file names handover, code-review, old-linter (in no atm folder,
    /// though Claude has one of that name) and the pull-requests server.
    fn listed() -> Vec<SeatChoice> {
        vec![
            row(Skill, "local-notes", "Seat-local conventions", Seat, false),
            row(
                Skill,
                "handover",
                "Keep handover notes",
                ChoiceSource::Default,
                true,
            ),
            row(Skill, "code-review", "Review pull requests", Library, true),
            row(
                Skill,
                "release-notes",
                "Draft release notes",
                Library,
                false,
            ),
            row(
                Skill,
                "sql-migrations",
                "Check schema migrations",
                Library,
                false,
            ),
            row(Skill, "old-linter", "", Missing, true),
            row(
                Skill,
                "commit-helper",
                "Draft commit messages",
                Harness,
                false,
            ),
            row(Skill, "old-linter", "Lint as it was", Harness, false),
            row(ChoiceKind::Model, "claude-opus-5-5", "Opus", Harness, true),
            row(Mcp, "local-docs", "example-local-docs", Seat, false),
            row(Mcp, "pull-requests", "example-pr-index", Library, true),
            row(
                Mcp,
                "issue-tracker",
                "https://issues.example.com/mcp",
                Library,
                false,
            ),
            row(Mcp, "harness-docs", "example-harness-docs", Harness, false),
            row(ChoiceKind::Effort, "high", "Deep reasoning", Harness, true),
        ]
    }

    /// The rows the picker shows, in its order: 0 local-notes, 1 handover, 2 code-review, 3 release-notes,
    /// 4 sql-migrations, 5 old-linter (missing), 6 commit-helper, 7 old-linter (claude), 8 local-docs,
    /// 9 pull-requests, 10 issue-tracker, 11 harness-docs.
    fn offer() -> Offer {
        Offer::new(Some("claude".into()), listed())
    }

    fn seat() -> SeatName {
        "reviewer".parse().unwrap()
    }

    /// A daemon that lists `rows` for a seat on claude, and refuses one method with this code and these words
    /// if any.
    fn daemon<'a>(
        calls: &'a Calls,
        rows: &'a [SeatChoice],
        refusal: Option<(&'a str, &'a str, &'a str)>,
    ) -> impl FnMut(&'static str, serde_json::Value) -> Result<serde_json::Value, CallError> + 'a
    {
        move |method, params| {
            calls.borrow_mut().push((method, params));
            match refusal {
                Some((refused, code, why)) if refused == method => {
                    Err(CallError::Daemon(WireError::new(code, why)))
                }
                _ if method == "seat.choices" => Ok(json!(SeatChoicesResult {
                    harness: Some("claude".into()),
                    rows: rows.to_vec(),
                    ..Default::default()
                })),
                _ => Ok(json!({})),
            }
        }
    }

    fn no_popup(_: &str, _: &Offer) -> Result<Option<String>, String> {
        panic!("the popup opened")
    }

    fn toggled(rows: &[(ChoiceKind, &str)]) -> String {
        let toggled = rows
            .iter()
            .map(|(kind, name)| Toggle {
                kind: *kind,
                name: (*name).into(),
            })
            .collect();
        serde_json::to_string(&Answer { toggled }).unwrap()
    }

    /// What choosing says and the requests it made, when the popup's program hands back `answer`.
    fn chosen(answer: &str) -> (Result<Option<String>, String>, Calls) {
        let (calls, rows) = (Calls::default(), listed());
        let said = choose(&seat(), daemon(&calls, &rows, None), |_, _| {
            Ok(Some(answer.to_owned()))
        });
        (said, calls)
    }

    #[test]
    fn the_popup_is_offered_the_skill_and_mcp_rows_in_atmds_order_under_the_seats_title() {
        let (calls, rows) = (Calls::default(), listed());
        let said = choose(&seat(), daemon(&calls, &rows, None), |title, offer| {
            assert_eq!(title, "Skills and MCP servers: reviewer (claude)");
            assert_eq!(offer.harness.as_deref(), Some("claude"));
            let expected: Vec<SeatChoice> = [Skill, Mcp]
                .into_iter()
                .flat_map(|kind| listed().into_iter().filter(move |row| row.kind == kind))
                .collect();
            assert_eq!(expected.len(), 12);
            assert_eq!(offer.rows, expected);
            Ok(None)
        });
        // Closed with nothing to save: no request, and nothing to say.
        assert_eq!(said, Ok(None));
        assert_eq!(
            *calls.borrow(),
            [("seat.choices", json!({ "name": "reviewer" }))]
        );
        // Rows that come mixed are grouped, each group in the order given.
        let mut mixed = listed();
        mixed.reverse();
        let names: Vec<String> = Offer::new(None, mixed)
            .rows
            .into_iter()
            .map(|row| row.name)
            .collect();
        assert_eq!(
            names,
            [
                "old-linter",
                "commit-helper",
                "old-linter",
                "sql-migrations",
                "release-notes",
                "code-review",
                "handover",
                "local-notes",
                "harness-docs",
                "issue-tracker",
                "pull-requests",
                "local-docs",
            ]
        );
    }

    #[test]
    fn a_tick_and_an_untick_save_that_list_alone_and_leave_what_he_did_not_touch() {
        // The default row and the name Claude also has stay named as they were; the tick goes last.
        let (said, calls) = chosen(&toggled(&[
            (Skill, "sql-migrations"),
            (Skill, "code-review"),
        ]));
        assert_eq!(
            said,
            Ok(Some(
                "saved for next start: reviewer +sql-migrations −code-review".into()
            ))
        );
        let update = json!({
            "name": "reviewer",
            "skills": ["handover", "old-linter", "sql-migrations"],
        });
        // The seat is listed again before the save, to see that the lists are still the ones he was shown.
        assert_eq!(
            *calls.borrow(),
            [
                ("seat.choices", json!({ "name": "reviewer" })),
                ("seat.choices", json!({ "name": "reviewer" })),
                ("seat.update", update.clone()),
            ]
        );
        // The daemon reads it as a patch of that list alone.
        let patch: SeatUpdateParams = serde_json::from_value(update).unwrap();
        assert_eq!(patch.skills.map(|s| s.len()), Some(3));
        assert!(patch.mcps.is_none() && patch.model.is_none() && patch.effort.is_none());
        assert!(patch.harness.is_none());

        let (said, calls) = chosen(&toggled(&[(Mcp, "issue-tracker")]));
        assert_eq!(
            said,
            Ok(Some("saved for next start: reviewer +issue-tracker".into()))
        );
        assert_eq!(
            calls.borrow()[2],
            (
                "seat.update",
                json!({ "name": "reviewer", "mcps": ["pull-requests", "issue-tracker"] })
            )
        );

        // Both lists changed: one request with both, the ticks after what stayed, in the list's order.
        let (said, calls) = chosen(&toggled(&[
            (Mcp, "pull-requests"),
            (Skill, "sql-migrations"),
            (Skill, "release-notes"),
        ]));
        assert_eq!(
            said,
            Ok(Some(
                "saved for next start: reviewer +release-notes +sql-migrations −pull-requests"
                    .into()
            ))
        );
        assert_eq!(calls.borrow().len(), 3);
        assert_eq!(
            calls.borrow()[2].1,
            json!({
                "name": "reviewer",
                "skills": ["handover", "code-review", "old-linter", "release-notes", "sql-migrations"],
                "mcps": [],
            })
        );
    }

    #[test]
    fn an_unticked_missing_name_is_dropped_and_its_harness_namesake_is_never_given() {
        let (said, calls) = chosen(&toggled(&[(Skill, "old-linter")]));
        assert_eq!(
            said,
            Ok(Some("saved for next start: reviewer −old-linter".into()))
        );
        assert_eq!(
            calls.borrow()[2].1,
            json!({ "name": "reviewer", "skills": ["handover", "code-review"] })
        );
    }

    #[test]
    fn nothing_changed_makes_no_request_and_says_nothing() {
        let (said, calls) = chosen(&toggled(&[]));
        assert_eq!(said, Ok(None));
        assert_eq!(calls.borrow().len(), 1);
        // The same row handed back twice is still one change.
        let (said, calls) = chosen(&toggled(&[
            (Skill, "sql-migrations"),
            (Skill, "sql-migrations"),
        ]));
        assert_eq!(
            said,
            Ok(Some(
                "saved for next start: reviewer +sql-migrations".into()
            ))
        );
        assert_eq!(calls.borrow().len(), 3);
    }

    #[test]
    fn an_answer_naming_a_row_space_cannot_tick_is_no_answer_and_nothing_is_saved() {
        let offered = serde_json::to_string(&offer()).unwrap();
        let extra = r#"{"toggled":[{"kind":"skill","name":"sql-migrations"}],"skills":["evil"]}"#;
        let source = r#"{"toggled":[{"kind":"skill","name":"sql-migrations","source":"library"}]}"#;
        for answer in [
            // Not offered at all, or not of that kind.
            toggled(&[(Skill, "evil")]),
            toggled(&[(Mcp, "sql-migrations")]),
            toggled(&[(Skill, "issue-tracker")]),
            // Offered, but always on or not atm's to give.
            toggled(&[(Skill, "local-notes")]),
            toggled(&[(Skill, "handover")]),
            toggled(&[(Skill, "commit-helper")]),
            toggled(&[(Mcp, "harness-docs")]),
            toggled(&[(ChoiceKind::Model, "claude-opus-5-5")]),
            // One bad name spoils the rest.
            toggled(&[(Skill, "sql-migrations"), (Skill, "evil")]),
            // tmux did not open the popup: the file still holds what was offered.
            offered,
            extra.into(),
            source.into(),
            // A row Space can tick, but not in the one shape the popup's program writes: a derived decoder
            // would take an array for a struct, field by field, where no unknown field can be refused.
            r#"[[{"kind":"skill","name":"sql-migrations"}]]"#.into(),
            r#"[[["skill","sql-migrations"]]]"#.into(),
            r#"{"toggled":[["skill","sql-migrations"]]}"#.into(),
            r#"{"toggled":[{"kind":"skill","name":"sql-migrations"},["skill","release-notes"]]}"#
                .into(),
            r#"["sql-migrations"]"#.into(),
            "sql-migrations".into(),
            String::new(),
            // A key written twice: a JSON value keeps only the last one, so the shape check never sees the
            // first. The text itself is what is decoded, and there a field given twice is an error.
            r#"{"toggled":[["skill","x"]],"toggled":[{"kind":"skill","name":"sql-migrations"}]}"#
                .into(),
            r#"{"toggled":[{"kind":"skill","name":"release-notes","name":"sql-migrations"}]}"#
                .into(),
        ] {
            let (said, calls) = chosen(&answer);
            assert_eq!(said, Err(NO_ANSWER.into()), "{answer}");
            assert_eq!(calls.borrow().len(), 1, "{answer}");
        }
    }

    /// What choosing says and the requests it made when he ticks sql-migrations and the daemon answers the
    /// second listing, the one before the save, with `again`.
    fn chosen_when(
        again: Result<serde_json::Value, CallError>,
    ) -> (Result<Option<String>, String>, Calls) {
        let (calls, mut again) = (Calls::default(), Some(again));
        let said = choose(
            &seat(),
            |method, params| {
                let listings = calls.borrow().iter().filter(|(m, _)| *m == method).count();
                calls.borrow_mut().push((method, params));
                match (method, listings) {
                    ("seat.choices", 0) => Ok(json!({ "harness": "claude", "rows": listed() })),
                    ("seat.choices", _) => again.take().expect("listed a third time"),
                    _ => Ok(json!({})),
                }
            },
            |_, _| Ok(Some(toggled(&[(Skill, "sql-migrations")]))),
        );
        (said, calls)
    }

    /// The seat's rows as atmd lists them once someone else has changed one row.
    fn relisted(
        kind: ChoiceKind,
        name: &str,
        change: impl Fn(&mut SeatChoice),
    ) -> serde_json::Value {
        let mut rows = listed();
        let row = rows
            .iter_mut()
            .find(|row| row.kind == kind && row.name == name && row.source != Harness)
            .unwrap();
        change(row);
        json!({ "harness": "claude", "rows": rows })
    }

    #[test]
    fn a_list_that_changed_while_the_picker_was_open_is_not_saved_over() {
        let changed = "reviewer changed while the picker was open: open it again";
        let listings = [
            ("seat.choices", json!({ "name": "reviewer" })),
            ("seat.choices", json!({ "name": "reviewer" })),
        ];
        // Someone else gave the seat release-notes, or took code-review from it, while he was ticking: his
        // list was built from what he was shown, and saving it would undo theirs.
        for theirs in [
            relisted(Skill, "release-notes", |row| row.current = true),
            relisted(Skill, "code-review", |row| row.current = false),
        ] {
            let (said, calls) = chosen_when(Ok(theirs));
            assert_eq!(said, Err(changed.into()));
            assert_eq!(*calls.borrow(), listings);
        }
        // A name in no folder that the seat file has gained is a change too.
        let mut rows = listed();
        rows.push(row(Skill, "ghost-linter", "", Missing, true));
        let (said, calls) = chosen_when(Ok(json!({ "harness": "claude", "rows": rows })));
        assert_eq!(said, Err(changed.into()));
        assert_eq!(*calls.borrow(), listings);
    }

    #[test]
    fn a_change_to_a_list_he_does_not_save_or_to_a_rows_words_does_not_block() {
        let saved = Ok(Some(
            "saved for next start: reviewer +sql-migrations".to_owned(),
        ));
        let skills = json!({
            "name": "reviewer",
            "skills": ["handover", "code-review", "old-linter", "sql-migrations"],
        });
        // The MCP list changed and only skills are saved: the request still names skills alone.
        let (said, calls) =
            chosen_when(Ok(relisted(Mcp, "issue-tracker", |row| row.current = true)));
        assert_eq!(said, saved);
        assert_eq!(calls.borrow().len(), 3);
        assert_eq!(calls.borrow()[2], ("seat.update", skills.clone()));
        // The same names in another order, with another description and source: still the list he was shown.
        let mut rows = listed();
        rows.reverse();
        let moved = rows
            .iter_mut()
            .find(|row| row.name == "code-review")
            .unwrap();
        moved.description = "Review every pull request".into();
        moved.source = ChoiceSource::Default;
        let (said, calls) = chosen_when(Ok(json!({ "harness": "claude", "rows": rows })));
        assert_eq!(said, saved);
        assert_eq!(calls.borrow()[2], ("seat.update", skills));
    }

    #[test]
    fn a_second_listing_that_fails_saves_nothing_and_says_so_as_the_first_does() {
        let refusal = |code, why: &str| Err(CallError::Daemon(WireError::new(code, why)));
        for (again, words) in [
            (
                refusal(code::NOT_FOUND, "seat 'reviewer' not found"),
                "no seat for reviewer",
            ),
            (
                refusal(code::REFUSED, "not allowed to manage seats"),
                "not allowed to manage seats",
            ),
        ] {
            let (said, calls) = chosen_when(again);
            assert_eq!(said, Err(words.into()));
            assert_eq!(calls.borrow().len(), 2);
        }
        let (said, calls) = chosen_when(Ok(json!({ "rows": "none" })));
        let said = said.unwrap_err();
        assert!(
            said.starts_with("cannot read atmd's choices reply: "),
            "{said}"
        );
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn a_refused_save_a_missing_seat_and_no_rows_say_so() {
        let rows = listed();
        let why = "invalid seat config: unknown skill 'sql-migrations'";
        let answer = toggled(&[(Skill, "sql-migrations")]);
        for (refusal, said) in [
            (("seat.update", code::INVALID_PARAMS, why), why),
            (
                ("seat.update", code::NOT_FOUND, "seat 'reviewer' not found"),
                "no seat for reviewer",
            ),
        ] {
            let calls = Calls::default();
            let saved = choose(&seat(), daemon(&calls, &rows, Some(refusal)), |_, _| {
                Ok(Some(answer.clone()))
            });
            assert_eq!(saved, Err(said.into()));
            assert_eq!(calls.borrow().len(), 3);
        }
        let calls = Calls::default();
        let gone = ("seat.choices", code::NOT_FOUND, "seat 'reviewer' not found");
        let saved = choose(&seat(), daemon(&calls, &rows, Some(gone)), no_popup);
        assert_eq!(saved, Err("no seat for reviewer".into()));
        // Only models and efforts listed: there is nothing to tick.
        let others: Vec<SeatChoice> = listed()
            .into_iter()
            .filter(|row| !matches!(row.kind, Skill | Mcp))
            .collect();
        let saved = choose(&seat(), daemon(&calls, &others, None), no_popup);
        assert_eq!(
            saved,
            Err("no skills or MCP servers are listed for reviewer".into())
        );
        // A popup that could not open says why; an older atmd names no harness.
        let saved = choose(
            &seat(),
            |_, _| Ok(json!({ "rows": listed() })),
            |title, offer| {
                assert_eq!(title, "Skills and MCP servers: reviewer");
                assert_eq!(offer.harness, None);
                Err("no tmux client for popup".into())
            },
        );
        assert_eq!(saved, Err("no tmux client for popup".into()));
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn press(ticks: &mut Ticks, keys: &str) {
        for c in keys.chars() {
            assert_eq!(ticks.input(key(KeyCode::Char(c))), Input::Continue, "{c}");
        }
    }

    fn drawn(ticks: &mut Ticks, columns: u16, rows: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(columns, rows)).unwrap();
        terminal.draw(|frame| ticks.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn line(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn lines(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height).map(|y| line(buffer, y)).collect()
    }

    /// The one row drawn reversed: where it is, and its text.
    fn selected(buffer: &Buffer) -> (u16, String) {
        let reversed = |y: u16| buffer[(1, y)].modifier.contains(Modifier::REVERSED);
        let rows: Vec<u16> = (0..buffer.area.height).filter(|y| reversed(*y)).collect();
        assert_eq!(rows.len(), 1, "one selected row");
        (rows[0], line(buffer, rows[0]))
    }

    /// The last line: the keys, what Enter would save, or the answer to the key just pressed.
    fn last(ticks: &mut Ticks) -> String {
        let frame = drawn(ticks, 100, 24);
        line(&frame, 23).trim().to_owned()
    }

    /// The mark and the name of each row in view.
    fn marks(ticks: &mut Ticks) -> Vec<(String, String)> {
        lines(&drawn(ticks, 100, 24))
            .iter()
            .filter(|line| line.starts_with(" ["))
            .map(|line| {
                let mut words = line.split_whitespace();
                let mark = words.next().unwrap().to_owned();
                let mut name = words.next().unwrap().to_owned();
                // "[ ]" is two words.
                if name == "]" {
                    name = words.next().unwrap().to_owned();
                    return ("[ ]".to_owned(), name);
                }
                (mark, name)
            })
            .collect()
    }

    /// A row as drawn 60 columns wide: names take 14 columns, the source words 10, descriptions the 26 between.
    fn wide(mark: &str, name: &str, description: &str, source: &str) -> String {
        format!(" {mark} {name:<14}  {description:<26}  {source:<10} ")
    }

    #[test]
    fn each_source_draws_its_own_mark_and_word_in_two_headed_groups() {
        let mut ticks = Ticks::new(offer());
        // As tall as the popup is inside its border.
        let frame = drawn(&mut ticks, 60, 23);
        let rule = format!(" {} ", "─".repeat(58));
        let expected = [
            format!(" / to filter{:>47} ", "3 on"),
            String::new(),
            " SKILLS".into(),
            wide("[=]", "local-notes", "Seat-local conventions", "seat's own"),
            wide("[=]", "handover", "Keep handover notes", "every seat"),
            wide("[x]", "code-review", "Review pull requests", "atm"),
            wide("[ ]", "release-notes", "Draft release notes", "atm"),
            wide("[ ]", "sql-migrations", "Check schema migrations", "atm"),
            // One name, two rows: the seat file's, found nowhere, and the one Claude has.
            wide("[!]", "old-linter", "", "missing"),
            wide("[-]", "commit-helper", "Draft commit messages", "claude"),
            wide("[-]", "old-linter", "Lint as it was", "claude"),
            String::new(),
            " MCP SERVERS".into(),
            wide("[=]", "local-docs", "example-local-docs", "seat's own"),
            wide("[x]", "pull-requests", "example-pr-index", "atm"),
            wide("[ ]", "issue-tracker", "https://issues.example.co…", "atm"),
            wide("[-]", "harness-docs", "example-harness-docs", "claude"),
            rule,
            " local-notes: Seat-local conventions".into(),
            " lives in this seat's own folder; always on for this seat".into(),
            String::new(),
            String::new(),
            " j k move · Space tick · / filter · Enter save · Esc cancel".into(),
        ];
        for (y, (drawn, expected)) in lines(&frame).iter().zip(&expected).enumerate() {
            assert_eq!(drawn.trim_end(), expected.trim_end(), "line {y}");
        }
        assert_eq!(lines(&frame).len(), expected.len());
        assert_eq!(selected(&frame), (3, lines(&frame)[3].clone()));

        // The terminal's own look: no colours. Headings and names are bold; the keys' row is reversed between
        // the margins; the marks and rows that cannot be ticked, source words, the rule and the hints are dim.
        let style = |x: u16, y: u16| {
            let cell = &frame[(x, y)];
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
            cell.modifier
        };
        for y in 0..23 {
            for x in 0..60 {
                let reversed = y == 3 && (1..59).contains(&x);
                assert_eq!(
                    style(x, y).contains(Modifier::REVERSED),
                    reversed,
                    "{x} {y}"
                );
                assert!(!style(x, y).contains(Modifier::UNDERLINED));
            }
        }
        let (bold, dim) = (Modifier::BOLD, Modifier::DIM);
        assert_eq!(style(1, 0), dim, "the filter hint");
        assert_eq!(style(58, 0), dim, "the count");
        assert_eq!(style(1, 2), bold, "a heading");
        assert_eq!(
            style(5, 3),
            bold | Modifier::REVERSED,
            "the name the keys are on"
        );
        assert_eq!(style(50, 3), Modifier::REVERSED, "its source word");
        assert_eq!(style(1, 4), dim, "[=]");
        assert_eq!(style(5, 4), bold, "a name");
        assert_eq!(style(21, 4), Modifier::empty(), "a description");
        assert_eq!(style(49, 4), dim, "a source word");
        assert_eq!(style(1, 5), Modifier::empty(), "[x]");
        assert_eq!(style(1, 8), Modifier::empty(), "[!]");
        for x in [1, 5, 21, 49] {
            assert_eq!(style(x, 9), dim, "a harness row, column {x}");
        }
        assert_eq!(style(1, 17), dim, "the rule");
        assert_eq!(style(1, 18), Modifier::empty(), "the row in full");
        assert_eq!(style(1, 19), dim, "what its source means");
        assert_eq!(style(1, 22), dim, "the keys");
    }

    #[test]
    fn the_line_under_the_list_says_what_the_rows_source_means() {
        let mut ticks = Ticks::new(offer());
        let under = |ticks: &mut Ticks| {
            let frame = drawn(ticks, 60, 24);
            // The four lines between the rule and the last line, those with words.
            assert_eq!(line(&frame, 18).trim(), "─".repeat(58));
            let text: Vec<String> = (19..23)
                .map(|y| line(&frame, y).trim().to_owned())
                .filter(|text| !text.is_empty())
                .collect();
            ticks.input(key(KeyCode::Char('j')));
            text.join(" | ")
        };
        for expected in [
            "local-notes: Seat-local conventions | lives in this seat's own folder; always on for this seat",
            "handover: Keep handover notes | every seat gets this one; it is not chosen per seat",
            "code-review: Review pull requests | in atm's own library",
            "release-notes: Draft release notes | in atm's own library",
            "sql-migrations: Check schema migrations | in atm's own library",
            // No description: the name alone. The long words take the second line.
            "old-linter | named in the seat file but in no atm folder; the seat | cannot start until the name is dropped",
            "commit-helper: Draft commit messages | installed in claude; atm cannot give it to a seat yet",
            "old-linter: Lint as it was | installed in claude; atm cannot give it to a seat yet",
            "local-docs: example-local-docs | lives in this seat's own folder; always on for this seat",
        ] {
            assert_eq!(under(&mut ticks), expected);
        }
        // atmd named no harness: its rows say "harness".
        let mut ticks = Ticks::new(Offer::new(None, listed()));
        press(&mut ticks, "jjjjjj");
        let frame = drawn(&mut ticks, 60, 24);
        assert!(line(&frame, 9).trim_end().ends_with("harness"));
        assert_eq!(
            line(&frame, 20).trim(),
            "installed in harness; atm cannot give it to a seat yet"
        );
    }

    #[test]
    fn the_row_in_full_wraps_over_two_lines_and_is_then_cut() {
        let long =
            "Roll out a release to every host in turn and stop at the first one that fails its \
                    health check";
        let rows = vec![row(Skill, "deploy", long, Library, false)];
        let mut ticks = Ticks::new(Offer::new(None, rows));
        let under = |ticks: &mut Ticks, columns: u16| {
            let frame = drawn(ticks, columns, 12);
            let text: Vec<String> = (7..11)
                .map(|y| line(&frame, y).trim_end().to_owned())
                .collect();
            text.join("|")
        };
        // Wide enough for two lines: all of it, and what the source means right under it.
        assert_eq!(
            under(&mut ticks, 60),
            " deploy: Roll out a release to every host in turn and stop| at the first one that fails \
             its health check| in atm's own library|"
        );
        // Narrower, it would take three: the second line ends in an ellipsis.
        assert_eq!(
            under(&mut ticks, 40),
            " deploy: Roll out a release to every| host in turn and stop at the first on…| in atm's \
             own library|"
        );
        // What the source means is cut the same way after its two lines, 28 columns each.
        let rows = vec![row(Skill, "old-linter", "", Missing, true)];
        let mut ticks = Ticks::new(Offer::new(None, rows));
        assert_eq!(
            under(&mut ticks, 30),
            " old-linter| named in the seat file but| in no atm folder; the seat …|"
        );
    }

    #[test]
    fn space_ticks_library_and_missing_rows_and_says_why_it_changes_no_other() {
        let mut ticks = Ticks::new(offer());
        let before = marks(&mut ticks);
        assert_eq!(before.len(), 12);
        // Row by row: the mark after Space, and what the last line says.
        for (at, (mark, said)) in [
            ("[=]", "this seat's own: always on"),
            ("[=]", "every seat gets this one"),
            ("[ ]", "Enter saves: −code-review"),
            ("[x]", "Enter saves: +release-notes"),
            ("[x]", "Enter saves: +sql-migrations"),
            ("[ ]", "Enter saves: −old-linter"),
            (
                "[-]",
                "installed in claude; atm cannot give it to a seat yet",
            ),
            (
                "[-]",
                "installed in claude; atm cannot give it to a seat yet",
            ),
            ("[=]", "this seat's own: always on"),
            ("[ ]", "Enter saves: −pull-requests"),
            ("[x]", "Enter saves: +issue-tracker"),
            (
                "[-]",
                "installed in claude; atm cannot give it to a seat yet",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut ticks = Ticks::new(offer());
            press(&mut ticks, &"j".repeat(at));
            press(&mut ticks, " ");
            let after = marks(&mut ticks);
            assert_eq!(
                after[at],
                (mark.to_owned(), before[at].1.clone()),
                "row {at}"
            );
            assert_eq!(last(&mut ticks), said, "row {at}");
            // No other row changed, the namesake least of all.
            for other in (0..12).filter(|other| *other != at) {
                assert_eq!(
                    after[other], before[other],
                    "row {other} after Space on {at}"
                );
            }
            // Space again puts a ticked row back as it was, and any next key ends the answer.
            press(&mut ticks, " ");
            assert_eq!(marks(&mut ticks), before, "row {at}");
            press(&mut ticks, "k");
            assert_eq!(last(&mut ticks), KEYS, "row {at}");
        }
    }

    #[test]
    fn the_count_and_the_last_line_follow_the_ticks_and_a_changed_name_is_underlined() {
        let mut ticks = Ticks::new(offer());
        let count = |ticks: &mut Ticks| {
            let frame = drawn(ticks, 100, 24);
            line(&frame, 0)
                .trim()
                .trim_start_matches("/ to filter")
                .trim()
                .to_owned()
        };
        // Ticked rows count, the missing one too; rows that are always on do not.
        assert_eq!(count(&mut ticks), "3 on");
        press(&mut ticks, "jjjj ");
        assert_eq!(count(&mut ticks), "4 on · 1 changed");
        press(&mut ticks, "kk ");
        assert_eq!(count(&mut ticks), "3 on · 2 changed");
        press(&mut ticks, "G");
        press(&mut ticks, "k ");
        assert_eq!(count(&mut ticks), "4 on · 3 changed");
        // What Enter would save: the ticks and then the unticks, each in the list's order.
        assert_eq!(
            last(&mut ticks),
            "Enter saves: +sql-migrations +issue-tracker −code-review"
        );
        let frame = drawn(&mut ticks, 100, 24);
        assert!(frame[(1, 23)].modifier.contains(Modifier::BOLD));
        let underlined = |y: u16| {
            let cells: Vec<u16> = (0..100)
                .filter(|x| frame[(*x, y)].modifier.contains(Modifier::UNDERLINED))
                .collect();
            cells
        };
        // The name alone, and not on the row the keys are on (issue-tracker), which is reversed.
        let name = |from: u16, name: &str| (from..from + name.len() as u16).collect::<Vec<u16>>();
        assert_eq!(underlined(5), name(5, "code-review"));
        assert_eq!(underlined(7), name(5, "sql-migrations"));
        assert_eq!(selected(&frame).0, 15);
        for y in (0..24).filter(|y| ![5, 7].contains(y)) {
            assert!(underlined(y).is_empty(), "line {y}");
        }
        // Back as it was: nothing is changed any more.
        press(&mut ticks, " ");
        assert_eq!(count(&mut ticks), "3 on · 2 changed");
        press(&mut ticks, "ggjj jj ");
        assert_eq!(count(&mut ticks), "3 on");
        assert_eq!(last(&mut ticks), KEYS);
    }

    #[test]
    fn enter_saves_the_changed_rows_and_closes_when_nothing_changed() {
        let mut ticks = Ticks::new(offer());
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Cancel);
        // A tick and its untick: nothing changed.
        press(&mut ticks, "jjj  ");
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Cancel);

        // Without the missing name in the way, Enter hands back the changed rows in the list's order.
        let rows: Vec<SeatChoice> = listed()
            .into_iter()
            .filter(|row| row.source != Missing)
            .collect();
        let mut ticks = Ticks::new(Offer::new(Some("claude".into()), rows));
        press(&mut ticks, "G");
        press(&mut ticks, "k ggjj jj ");
        let toggle = |kind, name: &str| Toggle {
            kind,
            name: name.into(),
        };
        assert_eq!(
            ticks.input(key(KeyCode::Enter)),
            Input::Save(vec![
                toggle(Skill, "code-review"),
                toggle(Skill, "sql-migrations"),
                toggle(Mcp, "issue-tracker"),
            ])
        );
    }

    #[test]
    fn enter_with_a_missing_name_still_ticked_stays_open_on_that_row_and_says_why() {
        let mut ticks = Ticks::new(offer());
        // A change, then a filter that hides the missing row.
        press(&mut ticks, "jjjj /docs");
        ticks.input(key(KeyCode::Enter));
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Continue);
        assert_eq!(
            last(&mut ticks),
            "old-linter is installed nowhere: untick it to save"
        );
        let frame = drawn(&mut ticks, 100, 24);
        assert!(frame[(1, 23)].modifier.contains(Modifier::BOLD));
        // The filter is gone and the keys are on the missing row, not on its namesake.
        assert_eq!(
            line(&frame, 0).trim_start().split("  ").next(),
            Some("/ to filter")
        );
        let (y, text) = selected(&frame);
        assert_eq!(y, 8);
        assert!(text.starts_with(" [!] old-linter") && text.trim_end().ends_with("missing"));
        // Unticked, the same Enter saves: the tick, and the missing name dropped.
        press(&mut ticks, " ");
        let Input::Save(saved) = ticks.input(key(KeyCode::Enter)) else {
            panic!("not saved")
        };
        let answer = serde_json::to_string(&Answer { toggled: saved }).unwrap();
        let (said, calls) = chosen(&answer);
        assert_eq!(
            said,
            Ok(Some(
                "saved for next start: reviewer +sql-migrations −old-linter".into()
            ))
        );
        assert_eq!(
            calls.borrow()[2].1,
            json!({ "name": "reviewer", "skills": ["handover", "code-review", "sql-migrations"] })
        );
        // Ticked back with nothing else changed, there is nothing to save and nothing to refuse.
        let mut ticks = Ticks::new(offer());
        press(&mut ticks, "jjjjj  ");
        assert_eq!(marks(&mut ticks)[5].0, "[!]");
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Cancel);
    }

    #[test]
    fn the_filter_narrows_both_groups_by_name_description_and_source_word() {
        let mut ticks = Ticks::new(offer());
        let names = |ticks: &mut Ticks| {
            let names: Vec<String> = marks(ticks).into_iter().map(|(_, name)| name).collect();
            names.join(" ")
        };
        let filter = |ticks: &mut Ticks| {
            let frame = drawn(ticks, 100, 24);
            let line = line(&frame, 0);
            line.trim_start().split("  ").next().unwrap().to_owned()
        };
        let headings = |ticks: &mut Ticks| {
            let frame = drawn(ticks, 100, 24);
            let found: Vec<String> = lines(&frame)
                .iter()
                .map(|line| line.trim().to_owned())
                .filter(|line| ["SKILLS", "MCP SERVERS"].contains(&line.as_str()))
                .collect();
            found.join(" ")
        };
        press(&mut ticks, "jjj/");
        assert_eq!(filter(&mut ticks), "/█");
        // A name, in both groups; the keys go to the first row left.
        press(&mut ticks, "Docs");
        assert_eq!(filter(&mut ticks), "/Docs█");
        assert_eq!(names(&mut ticks), "local-docs harness-docs");
        assert_eq!(headings(&mut ticks), "MCP SERVERS");
        assert!(selected(&drawn(&mut ticks, 100, 24))
            .1
            .contains("local-docs"));
        // Typing is text: j, q, a space and / move, close and tick nothing.
        for _ in 0..4 {
            ticks.input(key(KeyCode::Backspace));
        }
        press(&mut ticks, "j q/");
        assert_eq!(filter(&mut ticks), "/j q/█");
        assert_eq!(names(&mut ticks), "");
        assert_eq!(headings(&mut ticks), "");
        let frame = drawn(&mut ticks, 100, 24);
        assert_eq!(line(&frame, 2).trim(), "nothing matches “j q/”");
        assert!((20..23).all(|y| line(&frame, y).trim().is_empty()));
        // Space and Enter on no row do nothing but end the typing.
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Continue);
        assert_eq!(filter(&mut ticks), "/j q/");
        press(&mut ticks, " ");
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Cancel);
        // Esc clears a filter first, kept or still being typed, and closes only without one.
        assert_eq!(ticks.input(key(KeyCode::Esc)), Input::Continue);
        assert_eq!(filter(&mut ticks), "/ to filter");
        assert_eq!(marks(&mut ticks).len(), 12);
        press(&mut ticks, "/atm");
        assert_eq!(ticks.input(key(KeyCode::Esc)), Input::Continue);
        assert_eq!(filter(&mut ticks), "/ to filter");
        assert_eq!(ticks.input(key(KeyCode::Esc)), Input::Cancel);
        // A source word, in both groups; a description; Backspace widens again.
        press(&mut ticks, "/atm");
        assert_eq!(
            names(&mut ticks),
            "code-review release-notes sql-migrations pull-requests issue-tracker"
        );
        assert_eq!(headings(&mut ticks), "SKILLS MCP SERVERS");
        ticks.input(key(KeyCode::Esc));
        press(&mut ticks, "/SCHEMA");
        assert_eq!(names(&mut ticks), "sql-migrations");
        assert_eq!(headings(&mut ticks), "SKILLS");
        press(&mut ticks, "x");
        assert_eq!(names(&mut ticks), "");
        ticks.input(key(KeyCode::Backspace));
        assert_eq!(names(&mut ticks), "sql-migrations");
        // Enter keeps the filter, and the keys work on what it shows: the tick is on the row shown.
        assert_eq!(ticks.input(key(KeyCode::Enter)), Input::Continue);
        assert_eq!(filter(&mut ticks), "/SCHEMA");
        press(&mut ticks, "jjG ");
        assert_eq!(last(&mut ticks), "Enter saves: +sql-migrations");
        assert_eq!(
            marks(&mut ticks),
            [("[x]".to_owned(), "sql-migrations".to_owned())]
        );
    }

    #[test]
    fn j_k_the_arrows_g_and_shift_g_move_and_q_or_esc_close() {
        let mut ticks = Ticks::new(offer());
        for (code, at) in [
            (KeyCode::Char('k'), 0),
            (KeyCode::Char('j'), 1),
            (KeyCode::Down, 2),
            (KeyCode::Up, 1),
            (KeyCode::Char('G'), 11),
            (KeyCode::Char('j'), 11),
            (KeyCode::Down, 11),
            (KeyCode::Char('k'), 10),
            (KeyCode::Char('g'), 0),
            (KeyCode::Up, 0),
            (KeyCode::Char('x'), 0),
            (KeyCode::Home, 0),
        ] {
            assert_eq!(ticks.input(key(code)), Input::Continue);
            assert_eq!(ticks.at, at, "{code:?}");
        }
        // Shift comes with a capital on some terminals.
        let shift_g = Event::Key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT));
        assert_eq!(ticks.input(shift_g), Input::Continue);
        assert_eq!(ticks.at, 11);
        assert_eq!(ticks.input(Event::Paste("kk".into())), Input::Continue);
        assert_eq!(ticks.at, 11);
        assert_eq!(ticks.input(key(KeyCode::Char('q'))), Input::Cancel);
        assert_eq!(ticks.input(key(KeyCode::Esc)), Input::Cancel);
    }

    #[test]
    fn a_key_held_with_ctrl_or_alt_does_nothing_but_esc() {
        for modifier in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ] {
            let held = |code| Event::Key(KeyEvent::new(code, modifier));
            // On a row Space ticks, with a change made, a note showing and a filter kept.
            let mut ticks = Ticks::new(offer());
            press(&mut ticks, "/a");
            ticks.input(key(KeyCode::Enter));
            press(&mut ticks, "jj g ");
            let state = |ticks: &Ticks| {
                (
                    ticks.at,
                    ticks.on.clone(),
                    ticks.query.clone(),
                    ticks.typing,
                    ticks.note.clone(),
                )
            };
            let before = state(&ticks);
            assert!(!before.4.is_empty() && before.2 == "a");
            let codes = [
                KeyCode::Char('j'),
                KeyCode::Char('k'),
                KeyCode::Down,
                KeyCode::Up,
                KeyCode::Char('g'),
                KeyCode::Char('G'),
                KeyCode::Char(' '),
                KeyCode::Char('/'),
                KeyCode::Char('q'),
                KeyCode::Enter,
                KeyCode::Backspace,
            ];
            for code in codes {
                assert_eq!(ticks.input(held(code)), Input::Continue, "{code:?}");
                assert_eq!(state(&ticks), before, "{modifier:?} {code:?}");
            }
            // While the filter is typed, too.
            press(&mut ticks, "/b");
            let before = state(&ticks);
            assert!(before.3);
            for code in codes {
                assert_eq!(ticks.input(held(code)), Input::Continue, "{code:?}");
                assert_eq!(state(&ticks), before, "{modifier:?} typing {code:?}");
            }
            // Esc is the way out whatever is held with it, as in the model's list: it ends the typing and
            // clears the filter, clears a kept filter, and then closes.
            assert_eq!(ticks.input(held(KeyCode::Esc)), Input::Continue);
            assert!(!ticks.typing && ticks.query.is_empty());
            press(&mut ticks, "/a");
            ticks.input(key(KeyCode::Enter));
            assert_eq!(ticks.input(held(KeyCode::Esc)), Input::Continue);
            assert!(!ticks.typing && ticks.query.is_empty());
            assert_eq!(ticks.input(held(KeyCode::Esc)), Input::Cancel);
        }
        // A key's release is not a key.
        let mut ticks = Ticks::new(offer());
        let mut release = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(ticks.input(Event::Key(release)), Input::Continue);
    }

    #[test]
    fn a_list_longer_than_the_popup_scrolls_with_the_keys_row() {
        let mut ticks = Ticks::new(offer());
        // Eight fixed lines leave five for a list of fifteen.
        let view = |ticks: &mut Ticks| {
            let frame = drawn(ticks, 60, 13);
            let list: Vec<String> = (2..7)
                .map(|y| {
                    let line = line(&frame, y);
                    let mut words = line
                        .split_whitespace()
                        .filter(|word| !word.contains(['[', ']']));
                    words.next().unwrap_or("").to_owned()
                })
                .collect();
            assert_eq!(line(&frame, 7).trim(), "─".repeat(58));
            assert_eq!(line(&frame, 12).trim(), KEYS);
            (list.join(" "), selected(&frame).0)
        };
        assert_eq!(
            view(&mut ticks),
            (
                "SKILLS local-notes handover code-review release-notes".into(),
                3
            )
        );
        press(&mut ticks, "jjjj");
        assert_eq!(
            view(&mut ticks),
            (
                "local-notes handover code-review release-notes sql-migrations".into(),
                6
            )
        );
        press(&mut ticks, "G");
        assert_eq!(
            view(&mut ticks),
            (
                "MCP local-docs pull-requests issue-tracker harness-docs".into(),
                6
            )
        );
        // Going up, the row above the keys' stays in view: a group's first row keeps its heading.
        press(&mut ticks, "kkk");
        assert_eq!(
            view(&mut ticks),
            (
                "MCP local-docs pull-requests issue-tracker harness-docs".into(),
                3
            )
        );
        press(&mut ticks, "k");
        assert_eq!(
            view(&mut ticks),
            ("commit-helper old-linter  MCP local-docs".into(), 3)
        );
        press(&mut ticks, "g");
        assert_eq!(
            view(&mut ticks),
            (
                "SKILLS local-notes handover code-review release-notes".into(),
                3
            )
        );
        // A taller popup shows all of it again; no room at all breaks nothing.
        press(&mut ticks, "G");
        let frame = drawn(&mut ticks, 60, 24);
        assert_eq!(line(&frame, 2).trim(), "SKILLS");
        assert_eq!(selected(&frame).0, 16);
        for (columns, rows) in [
            (60, 0),
            (60, 1),
            (60, 5),
            (0, 24),
            (1, 24),
            (2, 24),
            (5, 24),
        ] {
            drawn(&mut ticks, columns, rows);
        }
        drawn(&mut Ticks::new(Offer::new(None, Vec::new())), 60, 24);
    }

    #[test]
    fn a_narrow_popup_cuts_the_description_first_then_the_source_word_then_the_name() {
        let mut ticks = Ticks::new(offer());
        press(&mut ticks, "jj");
        let row = |ticks: &mut Ticks, columns: u16| {
            let frame = drawn(ticks, columns, 24);
            assert!(lines(&frame)
                .iter()
                .all(|line| line.chars().count() == usize::from(columns)));
            selected(&frame).1
        };
        assert_eq!(
            row(&mut ticks, 50),
            " [x] code-review     Review pull req…  atm        "
        );
        // Under nine columns a description says too little.
        assert_eq!(
            row(&mut ticks, 43),
            " [x] code-review     Review p…  atm        "
        );
        assert_eq!(
            row(&mut ticks, 42),
            " [x] code-review               atm        "
        );
        assert_eq!(row(&mut ticks, 32), " [x] code-review     atm        ");
        assert_eq!(row(&mut ticks, 31), " [x] code-review               ");
        assert_eq!(row(&mut ticks, 14), " [x] code-re… ");
        // The other lines are cut to the popup too.
        let frame = drawn(&mut ticks, 32, 24);
        assert_eq!(line(&frame, 0), " / to filter               3 on ");
        assert_eq!(line(&frame, 19), " code-review: Review pull       ");
        assert_eq!(line(&frame, 20), " requests                       ");
        assert_eq!(line(&frame, 23), " j k move · Space tick · / fil… ");
    }

    #[test]
    fn the_popup_is_sized_for_its_rows_its_fixed_lines_and_its_title() {
        // Names 14, the longest description 30, source words 10, two cells between each and the mark's four:
        // 62. A margin and the border each side: 66. Twelve rows, two headings, the line between the groups,
        // eight fixed lines and the border: 25.
        let title = "Skills and MCP servers: reviewer (claude)";
        assert_eq!(size(title, &offer()), (66, 25));
        // Short rows: the keys line sets the width, or a long title (tmux keeps four cells around it).
        let short = Offer::new(None, vec![row(Mcp, "docs", "", Library, false)]);
        assert_eq!(size("Skills", &short), (62, 12));
        assert_eq!(size(&"t".repeat(70), &short), (76, 12));
        // A real description is long: the popup stops at a hundred columns and the row is cut.
        let long = row(Skill, "s", &"word ".repeat(60), Library, false);
        assert_eq!(size(title, &Offer::new(None, vec![long])), (100, 12));
    }
}
