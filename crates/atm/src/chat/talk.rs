//! The talk part: the conversation with one agent, what it is doing above the input, and the drafts written to each
//! agent.

use super::agents::working;
use super::app::{margin, Common, Effect, Mode, BLUE, BOLD, DIM, GREEN, RED, YELLOW};
use super::choices::Setting;
use super::copy::{Cut, Join};
use super::emoji::{self, Item, Offer, Pick};
use super::feed::{Stream, Update};
use super::links::Link;
use super::markdown;
use super::nvim::{self, Editor};
use super::picture::{self, Picture};
use super::text::{clean, clock, countdown, fit, local_time, shown, width, wrap, wrap_ranges};
use atm_core::address::Address;
use atm_core::id::MessageId;
use atm_core::limits::{MAX_IMAGE_COUNT, MAX_IMAGE_TOTAL};
use atm_core::message::Message;
use atm_protocol::{SendImage, SendParams};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Bound, Range};

/// How long a talk pane shows the end of a conversation before it counts as seen.
pub const SEEN_AFTER_MS: u64 = 2_000;
/// The most rows of draft the input box shows.
const INPUT_ROWS: usize = 8;
/// Below this many columns a header drops its message's id.
const IDS_FROM: usize = 40;

/// The messages of a conversation loaded at first, and how many more each time the reader scrolls past them.
pub const PAGE: usize = 200;

/// The keys of this part alone: first in its help, then last.
pub const HELP: &[(&str, &str)] = &[
    ("j k ↓ ↑", "pick a message; G newest"),
    ("Space", "dictate: hold to talk, or tap to start and stop"),
    ("r", "reply to the picked message"),
    (
        "e",
        "edit the picked message, if it is yours and not yet seen",
    ),
    ("y", "copy the picked message, as it was written"),
    ("click", "pick a message, or click the box to start writing"),
    (
        "Esc",
        "let go of the picked message; ends a search; drops an edit",
    ),
    (
        "drag",
        "copy the text under the mouse: no bar or padding, wraps undone",
    ),
    ("wheel", "scroll the conversation"),
    (
        "Ctrl-click",
        "open a web link; in tmux that takes a line in tmux.conf (README)",
    ),
];
pub const HELP_WRITING: &[(&str, &str)] = &[
    (
        "Enter",
        "(writing) reply to selection, answer question, or send",
    ),
    (
        ":name Enter",
        "(writing) take the picked emoji; Tab to pick (plain emoji only)",
    ),
    ("Alt-Enter", "(writing) hold until its turn ends"),
    ("\\ Enter", "(writing) start a new line without sending"),
    ("Esc", "Vim keys with nvim 0.10 or newer; else stop writing"),
    (
        "j",
        "(conversation, newest picked or none) enter the Vim box",
    ),
    (
        "k Esc",
        "(Vim's keys) k on line one goes up; Esc leaves the box",
    ),
    ("PgUp PgDn", "(Vim box) scroll the messages"),
    (
        "Ctrl-V",
        "(writing) the clipboard's picture, as [Image #1]; so does the terminal's paste key",
    ),
    (
        "/model",
        "(writing) alone, or /effort: Enter opens a picker",
    ),
];

/// Everything that leaves the box at Enter, including pictures whose label he deleted.
#[derive(Debug, Default)]
struct Letter {
    text: String,
    pictures: Vec<(u32, Picture)>,
}

impl Letter {
    fn attached(&self) -> impl Iterator<Item = &(u32, Picture)> {
        self.pictures
            .iter()
            .filter(|(n, _)| self.text.contains(&picture::label(*n)))
    }

    /// Show all the picture labels when they fit; otherwise just the count.
    fn caption(&self, room: usize) -> Option<String> {
        let labels: Vec<_> = self
            .attached()
            .map(|(n, p)| picture::words(*n, p.media_type, p.bytes))
            .collect();
        if labels.is_empty() {
            return None;
        }
        let all = labels.join(" · ");
        Some(if width(&all) <= room {
            all
        } else {
            format!("{} pictures", labels.len())
        })
    }

    fn images(&self) -> Result<Vec<SendImage>, String> {
        let mut bytes = 0u64;
        let mut images = Vec::new();
        for (number, p) in self.attached() {
            if images.len() == MAX_IMAGE_COUNT {
                return Err(format!(
                    "a message can have at most {MAX_IMAGE_COUNT} pictures"
                ));
            }
            bytes = bytes.saturating_add(p.bytes);
            images.push(SendImage {
                number: *number,
                path: p.path.to_string_lossy().into_owned(),
            });
        }
        if bytes > MAX_IMAGE_TOTAL {
            let limit = MAX_IMAGE_TOTAL / (1024 * 1024);
            return Err(format!("the pictures exceed the {limit} MB total limit"));
        }
        Ok(images)
    }
}

#[derive(Debug, Default)]
struct Draft {
    letter: Letter,
    sending: Option<(Letter, Target)>,
    speech: Option<Speech>,
}

impl Draft {
    /// Validate the letter and its destination before moving either one into the flight.
    fn deliver(
        &mut self,
        c: &Common,
        agent: String,
        hold: bool,
        reader: &mut Reader,
    ) -> Result<Option<Effect>, String> {
        if self.sending.is_some() {
            return Err("still sending this draft".into());
        }
        let body = self.letter.text.trim();
        if body.is_empty() {
            return Ok(None);
        }
        let images = self.letter.images()?;
        let edits = reader.editing(&agent);
        if edits.is_some_and(|id| !untaken(c).contains(&id)) {
            // Taken during composition: leave the words in the box but release the edit.
            reader.release();
            return Err("the agent has seen that message; Enter sends this as a new one".into());
        }
        let blocked = c.status().map_or(&[][..], |s| s.blocked.as_slice());
        // An edit keeps its urgency. A new message answers the oldest question unless held or addressed.
        let reply_to = match (edits, reader.picked()) {
            (Some(_), _) => None,
            (_, Some(id)) => Some(id.to_string()),
            _ if !hold => blocked.first().cloned(),
            _ => None,
        };
        let params = SendParams {
            to: (edits.is_none() && reply_to.is_none()).then(|| agent.clone()),
            blocker: edits.is_none()
                && !hold
                && !reply_to.as_ref().is_some_and(|id| blocked.contains(id)),
            reply_to,
            edits: edits.map(String::from),
            body: body.into(),
            images,
            as_: None,
            sent_at: None,
            wait: false,
            fyi: false,
            files: Vec::new(),
        };
        // Focus can change before the runner reports a switch; don't consume another agent's edit.
        let target = match (&reader.target, edits) {
            (Target::Edit(_, id), None) => Target::Picked(*id),
            _ => reader.release(),
        };
        self.sending = Some((std::mem::take(&mut self.letter), target));
        Ok(Some(Effect::Send(agent, params)))
    }

    /// Settle in the originating draft; the screen may have switched away or begun another letter.
    fn settle(&mut self, sent: bool) -> Option<Target> {
        let (letter, target) = self.sending.take()?;
        if sent {
            for (_, p) in letter.pictures {
                let _ = std::fs::remove_file(p.path);
            }
        } else {
            self.letter.text.insert_str(0, &letter.text);
            self.letter.pictures.splice(..0, letter.pictures);
            // Each new speech preview is written from its base, not from what's currently displayed.
            if let Some(s) = &mut self.speech {
                s.base.insert_str(0, &letter.text);
            }
        }
        Some(target)
    }
}

#[derive(Debug)]
struct Speech {
    base: String,
    preview: Option<String>,
}

impl Speech {
    fn with(&self, words: &str) -> String {
        let gap = if self.base.is_empty() || self.base.ends_with(char::is_whitespace) {
            ""
        } else {
            " "
        };
        format!("{}{gap}{words}", self.base)
    }
}

/// One box, whichever editor currently has its keys. Its plain cursor is always at the end.
#[derive(Debug, Default)]
struct Composer {
    editor: Editor,
    emoji: Pick,
    top: usize,
}

impl Composer {
    fn fresh(&mut self) {
        self.editor.forget_draft();
        self.emoji = Pick::default();
        self.top = 0;
    }

    fn cursor(&self, text: &str) -> Option<usize> {
        if !self.editor.on {
            return Some(text.len());
        }
        if !self.editor.holds(text) || !self.editor.writing() || self.editor.waiting {
            return None;
        }
        let (row, byte) = self.editor.at;
        Some(
            text.split_inclusive('\n')
                .take(row)
                .map(str::len)
                .sum::<usize>()
                + byte,
        )
    }

    fn paste(&mut self, text: &mut String, pasted: &str) {
        if !self.editor.paste(text, pasted) {
            text.push_str(pasted);
        }
    }

    fn emoji(&mut self, text: &mut String, erase: usize, glyph: &str) {
        if self.editor.on {
            self.editor.complete(text, erase, glyph);
        } else {
            for _ in 0..erase {
                text.pop();
            }
            text.push_str(glyph);
        }
        self.emoji = Pick::default();
    }

    fn offer(&self, text: &str, c: &Common) -> Option<Offer> {
        emoji::offer(text, self.cursor(text)?, c.mode == Mode::Insert)
    }

    /// A bare Enter belongs to the editor before it belongs to delivery.
    fn accept_enter(&mut self, c: &mut Common, text: &mut String) -> bool {
        let Some(at) = self.cursor(text) else {
            return false;
        };
        if let Some(offer) = emoji::offer(text, at, c.mode == Mode::Insert) {
            self.emoji(text, offer.erase, self.emoji.at(&offer).1.glyph);
        } else if text.get(..at).is_some_and(|s| s.ends_with('\\')) {
            if self.editor.on {
                self.editor.keys(text, "<BS><CR>");
            } else {
                text.pop();
                text.push('\n');
            }
        } else {
            return false;
        }
        self.report(c);
        true
    }

    /// An editor boundary command returns to the conversation (true: up to its newest message).
    fn key(&mut self, c: &mut Common, text: &mut String, key: KeyEvent) -> Option<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Char(':') && !ctrl && !key.modifiers.contains(KeyModifiers::ALT) {
            if let Some((n, glyph)) = self
                .cursor(text)
                .and_then(|at| emoji::exact(text, at, c.mode == Mode::Insert))
            {
                self.emoji(text, n, glyph);
                self.report(c);
                return None;
            }
        }
        if self.editor.on {
            // No external editor on Ctrl-G and no alternate newline on Ctrl-J while writing.
            if ctrl
                && (key.code == KeyCode::Char('g')
                    || (key.code == KeyCode::Char('j') && self.editor.writing()))
            {
                return None;
            }
            if let Some(told) = self.editor.keys(text, &nvim::name(key)?) {
                return (!told.is_empty()).then(|| told.iter().any(|s| s == "up"));
            }
        }
        match key.code {
            KeyCode::Esc => c.mode = Mode::Normal,
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char('u') if ctrl => text.clear(),
            KeyCode::Char('w') if ctrl => {
                text.truncate(text.trim_end().rfind(' ').map_or(0, |at| at + 1))
            }
            KeyCode::Char(ch) if !ctrl => text.push(ch),
            _ => {}
        }
        self.report(c);
        None
    }

    fn report(&mut self, c: &mut Common) {
        if let Some(note) = self.editor.take_note() {
            // Finishing speech can report a fault and try to open Vim at the same time.
            let note = match c.said.take() {
                Some(Err(earlier)) => format!("{earlier}; {note}"),
                _ => note,
            };
            c.say(note);
        }
    }
}

/// The message (if any) under each visible row of the conversation, including a picked outline.
#[derive(Default)]
pub(super) struct Targets {
    pub links: Vec<Link>,
    pub cuts: Vec<Cut>,
    area: Rect,
    first: usize, // page row at the top of the rectangle
    hits: Vec<(Range<usize>, MessageId)>,
}

impl Targets {
    pub fn at(&self, at: Position) -> Option<MessageId> {
        if !self.area.contains(at) {
            return None;
        }
        let y = self.first + usize::from(at.y - self.area.y);
        self.hits
            .iter()
            .find(|(rows, _)| rows.contains(&y))
            .map(|(_, id)| *id)
    }
}

/// The feed may replay, replace or withdraw an id in any order. A loaded id has just one place.
type Messages = BTreeMap<u64, Message>;

/// The count and end of the conversation at the moment we send `seen`.
#[derive(Debug)]
struct UnreadAnchor {
    count: u64,
    end: MessageId,
}

impl UnreadAnchor {
    fn first(&self, messages: &Messages, agent: &str) -> Option<MessageId> {
        let index = usize::try_from(self.count.checked_sub(1)?).ok()?;
        messages
            .range(..=self.end.number())
            .rev()
            .map(|(_, m)| m)
            .filter(|m| {
                matches!(&m.from, Address::Agent(id) if id == agent)
                    && matches!(&m.to, Address::Person(_))
                    && m.firing.is_none()
            })
            .nth(index)
            .map(|m| m.id)
    }
}

#[derive(Debug, Default)]
enum UnreadMark {
    #[default]
    Off,
    /// A send ended the mark; don't revive it for the same outstanding count.
    Dismissed,
    /// Follow the live count until it clears. Keep a snapshot only when we send `seen`.
    Live(Option<UnreadAnchor>),
    Kept(UnreadAnchor),
}

impl UnreadMark {
    fn observe(&mut self, count: u64, watching: bool) {
        match self {
            Self::Dismissed if count == 0 => *self = Self::Off,
            Self::Live(anchor) if count == 0 => {
                *self = anchor.take().map_or(Self::Off, Self::Kept);
            }
            Self::Off | Self::Kept(_) if count > 0 && !watching => *self = Self::Live(None),
            _ => {}
        }
    }

    fn first(&self, messages: &Messages, agent: &str, count: u64) -> Option<MessageId> {
        match self {
            Self::Off | Self::Dismissed => None,
            Self::Kept(anchor) => anchor.first(messages, agent),
            Self::Live(anchor) if count == 0 => anchor.as_ref()?.first(messages, agent),
            Self::Live(_) => UnreadAnchor {
                count,
                end: messages.values().next_back()?.id,
            }
            .first(messages, agent),
        }
    }
}

type Lines = Vec<Line<'static>>;

/// A copy range is local to a row's text, not the margin, bar, or a terminal rectangle.
#[derive(Default)]
struct Row {
    line: Line<'static>,
    copy: Option<(Range<usize>, Join)>,
}

impl Row {
    fn of(line: impl Into<Line<'static>>) -> Self {
        Self {
            line: line.into(),
            ..Self::default()
        }
    }
    fn kept(mut self, range: Range<usize>, join: Join) -> Self {
        self.copy = Some((range, join));
        self
    }
}

/// One message, with its leading dividers and gap. Row, mark and link coordinates stay local
/// until this block is projected into the window. Links keep markdown's (possibly non-row) order.
#[derive(Default)]
struct Block {
    base: usize,
    leading: usize,
    rows: Vec<Row>,
    id: Option<MessageId>,
    hit: Option<MessageId>,
    markdown: usize,
    links: Vec<Link>,
    marked: Option<usize>,
}

impl Block {
    fn range(&self) -> Range<usize> {
        self.base + self.leading..self.base + self.rows.len()
    }
}

/// Facts for the app and reader from exactly one projection of the body.
#[derive(Default)]
struct TalkFrame {
    targets: Targets,
    viewed: Viewed,
    scroll: usize,
    text_width: usize,
    need_older: bool,
}

/// Wide body width used when searching: the layout with room for tables and display formulas without wrapping,
/// tried as well as the last drawn body width (or alone before the first draw) while keeping horizontal rules bounded.
const SEARCH_WIDTH: usize = 1_024;

/// Lowers a single character for search and marking, folding final Greek sigma (`ς`) to `σ` so all Greek sigma
/// forms match identically in needle and haystack.
fn fold_char(ch: char) -> impl Iterator<Item = char> {
    let ch = if ch == 'ς' { 'σ' } else { ch };
    ch.to_lowercase()
}

/// Lowers a search query the same way [`shown_text`] lowers laid-out characters.
fn search_needle(query: &str) -> String {
    clean(query).chars().flat_map(fold_char).collect()
}

/// Search what can be copied, not the markdown source. Report the origin of each folded character;
/// separators between rows can match but have no cell to reverse.
fn shown_text(
    rows: &[Vec<Span<'static>>],
    kept: &[markdown::Kept],
    mut origin: impl FnMut(usize, usize, usize),
) -> String {
    let mut text = String::new();
    for (r, (spans, cut)) in rows.iter().zip(kept).enumerate() {
        if r > 0 {
            match cut {
                Some((_, Join::Space)) => text.push(' '),
                Some((_, Join::Tight)) => (),
                _ => text.push('\n'),
            }
        }
        let Some((skip, _)) = cut else { continue };
        let mut col = 0;
        for (i, ch) in spans
            .iter()
            .flat_map(|span| span.content.chars())
            .enumerate()
        {
            if col >= *skip {
                for folded in fold_char(ch) {
                    origin(text.len(), r, i);
                    text.push(folded);
                }
            }
            col += width(ch.encode_utf8(&mut [0; 4]));
        }
    }
    text
}

fn styled_chars(chars: impl Iterator<Item = (char, Style)>) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (ch, style) in chars {
        match spans.last_mut() {
            Some(span) if span.style == style => span.content.to_mut().push(ch),
            _ => spans.push(Span::styled(ch.to_string(), style)),
        }
    }
    spans
}

fn mark_matches(
    rows: &mut [Vec<Span<'static>>],
    kept: &[markdown::Kept],
    query: &str,
) -> Option<usize> {
    let needle = search_needle(query);
    if needle.is_empty() {
        return None;
    }
    let mut origins = Vec::new();
    let text = shown_text(rows, kept, |byte, r, c| origins.push((byte, r, c)));
    let mut marks = HashSet::new();
    for (start, found) in text.match_indices(&needle) {
        let first = origins.partition_point(|&(byte, _, _)| byte < start);
        marks.extend(
            origins
                .iter()
                .skip(first)
                .take_while(|&&(byte, _, _)| byte < start + found.len())
                .map(|&(_, r, c)| (r, c)),
        );
    }
    let first = marks.iter().map(|(r, _)| *r).min()?;
    for (r, row) in rows.iter_mut().enumerate() {
        let mut index = 0;
        let mut marked = false;
        *row = std::mem::take(row)
            .into_iter()
            .flat_map(|span| {
                styled_chars(span.content.chars().map(|ch| {
                    // A zero-width mark goes with its preceding character, even across a span boundary.
                    if index == 0 || width(ch.encode_utf8(&mut [0; 4])) > 0 {
                        marked = marks.contains(&(r, index));
                    }
                    index += 1;
                    (
                        ch,
                        if marked {
                            span.style.add_modifier(Modifier::REVERSED)
                        } else {
                            span.style
                        },
                    )
                }))
            })
            .collect();
    }
    Some(first)
}

/// A suspended older search belongs to the batch that can resume it, never to an idle conversation.
#[derive(Debug, Default)]
enum Paging {
    #[default]
    Open,
    AtStart,
    Loading {
        oldest: u64,
        // No batch row counts until the reset for this window arrives.
        older: Option<bool>,
        then: Option<SearchStep>,
    },
}

#[derive(Clone, Copy, Debug)]
struct SearchStep {
    before: u64,
    remaining: usize,
}

#[derive(Debug, Default)]
struct Conversation {
    messages: Messages,
    limit: usize,
    received: usize,
    paging: Paging,
}

impl Conversation {
    fn last(&self) -> usize {
        self.limit.max(PAGE)
    }

    fn get(&self, id: MessageId) -> Option<&Message> {
        self.messages.get(&id.number())
    }

    fn newest(&self) -> Option<MessageId> {
        self.messages.values().next_back().map(|m| m.id)
    }

    /// Read away from an exclusive message number in the chosen direction. Notices are never targets.
    fn candidates(&self, origin: Option<u64>, newer: bool) -> impl Iterator<Item = &Message> {
        use Bound::{Excluded, Unbounded};
        let bound = origin.map_or(Unbounded, Excluded);
        let bounds = if newer {
            (bound, Unbounded)
        } else {
            (Unbounded, bound)
        };
        let mut range = self.messages.range(bounds);
        std::iter::from_fn(move || {
            if newer {
                range.next()
            } else {
                range.next_back()
            }
        })
        .map(|(_, m)| m)
        .filter(|m| !m.notice)
    }

    fn request(&mut self, then: Option<SearchStep>) -> bool {
        let Some((&oldest, _)) = self.messages.first_key_value() else {
            return false;
        };
        let last = self.last();
        // A full window, including withdrawals and duplicates, is never proof of the start.
        if matches!(self.paging, Paging::Loading { .. })
            || last == usize::MAX
            || (matches!(self.paging, Paging::AtStart) && self.received < last)
        {
            return false;
        }
        // Search grows exponentially; scrolling asks for one more page.
        self.limit = if then.is_some() {
            last.saturating_mul(2)
        } else {
            last.saturating_add(PAGE)
        };
        self.paging = Paging::Loading {
            oldest,
            older: None,
            then,
        };
        true
    }

    fn reset(&mut self, last: usize) {
        self.received = 0;
        if last == PAGE {
            // The stream starts over; the requested window still belongs to this agent.
            *self = Self {
                limit: self.limit,
                ..Self::default()
            };
        } else if last == self.last() {
            if let Paging::Loading { older, .. } = &mut self.paging {
                older.get_or_insert(false);
            }
        }
    }

    /// Withdrawals and edits evict the old id even if it arrived out of order.
    fn receive(&mut self, m: Message) -> (Option<MessageId>, Option<SearchStep>) {
        let number = m.number();
        let newest = self.messages.keys().next_back().copied();
        let keep = !m.withdrawn
            && !self.messages.contains_key(&number)
            && !self.messages.values().any(|old| old.edits == Some(m.id));
        let evicted = if m.withdrawn {
            Some(m.id)
        } else {
            m.edits.filter(|_| keep)
        };
        self.received = self.received.saturating_add(1);
        if let Some(id) = evicted {
            self.messages.remove(&id.number());
        }
        if keep {
            self.messages.insert(number, m);
        }
        // Late rows from the old stream cannot acknowledge or close the new batch.
        if let Paging::Loading {
            oldest,
            older: Some(older),
            then,
        } = &mut self.paging
        {
            *older |= keep && number < *oldest;
            if newest.is_none_or(|n| number >= n) {
                let resume = then.take();
                self.paging = if !*older && newest == Some(number) {
                    Paging::AtStart
                } else {
                    Paging::Open
                };
                return (evicted, resume);
            }
        }
        (evicted, None)
    }
}

/// The message being edited *is* the selection; it cannot move until released.
#[derive(Debug, Default)]
enum Target {
    #[default]
    None,
    Picked(MessageId),
    Edit(String, MessageId),
}

#[derive(Debug, Default)]
struct Reader {
    target: Target,
    scroll: usize, // rows above the newest
    reveal: bool,  // a one-shot reveal needs the next layout's wrapped position
    follow: bool,  // keep a reply in sight while its box grows, until he scrolls
    query: Option<String>,
}

impl Reader {
    fn release(&mut self) -> Target {
        let target = std::mem::take(&mut self.target);
        self.select(None);
        target
    }

    fn picked(&self) -> Option<MessageId> {
        match self.target {
            Target::None => None,
            Target::Picked(id) | Target::Edit(_, id) => Some(id),
        }
    }

    fn editing(&self, shown: &str) -> Option<MessageId> {
        match &self.target {
            Target::Edit(agent, id) if agent == shown => Some(*id),
            _ => None,
        }
    }

    fn select(&mut self, id: Option<MessageId>) {
        if !matches!(self.target, Target::Edit(..)) {
            self.target = id.map_or(Target::None, Target::Picked);
            self.reveal = id.is_some();
            if id.is_none() {
                self.follow = false;
            }
        }
    }
}

#[derive(Debug, Default)]
struct Seen {
    watching: Option<(MessageId, u64)>,
    sent: Option<MessageId>,
    mark: UnreadMark,
}

impl Seen {
    fn tick(
        &mut self,
        c: &Common,
        now: u64,
        at_end: bool,
        drawn_end: Option<MessageId>,
    ) -> Vec<Effect> {
        let watching = at_end && c.shown && !c.mode.covers_body() && c.lost.is_none();
        let status = c.status();
        if let Some(a) = status {
            self.mark.observe(a.unseen, watching);
        }
        // A reply doesn't interrupt watching, but its two seconds start only once drawn.
        let Some((a, id)) = status.zip(drawn_end).filter(|_| watching) else {
            self.watching = None;
            return Vec::new();
        };
        let since = self
            .watching
            .filter(|(old, _)| *old == id)
            .map_or(now, |(_, since)| since);
        self.watching = Some((id, since));
        if a.unseen == 0 || self.sent == Some(id) || now.saturating_sub(since) < SEEN_AFTER_MS {
            return Vec::new();
        }
        if let UnreadMark::Live(anchor) = &mut self.mark {
            *anchor = Some(UnreadAnchor {
                count: a.unseen,
                end: id,
            });
        }
        self.sent = Some(id);
        vec![Effect::Seen(a.id.clone(), id.to_string())]
    }
}

#[derive(Debug, Default)]
struct Viewed {
    ids: HashSet<MessageId>,
    end: bool,
}

/// Conversation actions, independent of whether they came from a key, click, paste or pane request.
pub(super) enum Action<'a> {
    Write,
    Reply,
    Edit,
    Copy,
    Pick(isize),
    Select(MessageId),
    Scroll(isize),
    Dismiss,
    LeaveBox,
    StopLooking,
    Search(Option<String>),
    Find { newer: bool, times: usize },
    Type(KeyEvent),
    CycleEmoji(KeyEvent, bool),
    Paste(&'a str),
    Picture,
    Submit(Submit),
    StartSpeech(String),
    DropSpeech,
}

/// Only a bare Enter accepts a completion or continues a line. Alt-Enter always holds a send.
#[derive(PartialEq, Eq)]
pub(super) enum Submit {
    Enter,
    Send,
    Hold,
}

#[derive(Debug, Default)]
pub struct Talk {
    history: Conversation,
    reader: Reader,
    seen: Seen,
    viewed: Viewed,
    // Pane width outlives the conversation; a search before the next draw still uses it.
    drawn_width: usize,
    drafts: HashMap<String, Draft>,
    composer: Composer,
}

impl Talk {
    pub fn switched(&mut self) {
        self.let_go();
        self.history = Conversation::default();
        self.reader = Reader::default();
        self.seen = Seen::default();
        self.viewed = Viewed::default();
        self.composer.fresh();
    }

    pub fn last(&self) -> usize {
        self.history.last()
    }
    pub fn scroll(&self) -> usize {
        self.reader.scroll
    }

    pub fn update(&mut self, c: &mut Common, update: Update) {
        match update {
            Update::Reset(Stream::History(id, last)) if c.agent() == Some(&id) => {
                self.history.reset(last);
                if last == PAGE {
                    self.viewed = Viewed::default();
                    self.seen.watching = None;
                }
            }
            Update::NotSeen(id, up_to, _) if c.agent() == Some(&id) => {
                if self.seen.sent.is_some() && self.seen.sent == up_to.parse().ok() {
                    self.seen.sent = None;
                    self.seen.watching = None;
                }
            }
            Update::Message(id, m) if c.agent() == Some(&id) => {
                let (evicted, resume) = self.history.receive(m);
                if evicted.is_some() && evicted == self.picked() {
                    self.reader.select(None);
                }
                if let Some(step) = resume {
                    self.step_search(c, false, step);
                }
            }
            _ => {}
        }
    }

    pub fn tick(&mut self, c: &Common, now: u64) -> Vec<Effect> {
        let end = self
            .history
            .newest()
            .filter(|id| self.viewed.ids.contains(id));
        self.seen
            .tick(c, now, self.reader.scroll == 0 && self.viewed.end, end)
    }

    pub(super) fn act(&mut self, c: &mut Common, action: Action<'_>) -> Vec<Effect> {
        use Action::*;
        match action {
            Write if c.agent().is_none() => c.say("no agent selected"),
            Write => {
                self.reader.select(None);
                self.enter_box(c, true);
            }
            Reply if self.picked().is_some() && c.agent().is_some() => {
                self.reader.follow = true;
                self.enter_box(c, true);
            }
            Reply => c.say("j k pick a message, then r replies to it"),
            Edit => self.edit(c),
            Copy => match self.picked_message() {
                Some(m) => return vec![Effect::Copy(m.body.clone())],
                None => c.say("j k pick a message, then y copies it"),
            },
            Pick(steps) => {
                for _ in 0..steps.unsigned_abs() {
                    if steps > 0 && self.down_into_box(c) {
                        break;
                    }
                    self.pick(steps);
                }
            }
            Select(id) => self.pick_at(c, id),
            Scroll(by) => self.scroll_by(by),
            Dismiss => self.let_go(),
            LeaveBox => self.leave_box(c),
            StopLooking => self.stop_looking(),
            Search(None) if self.editing(c).is_some() => c.say("finish or Esc the edit first"),
            Search(None) => c.mode = Mode::Search(String::new()),
            Search(Some(query)) => {
                c.mode = Mode::Normal;
                if !query.is_empty() && !matches!(self.reader.target, Target::Edit(..)) {
                    self.reader.query = Some(query);
                    self.search_step(c, false, 1);
                }
            }
            Find { newer, times } => self.search_step(c, newer, times),
            CycleEmoji(_, back) if self.step_emoji(c, back) => (),
            CycleEmoji(key, _) | Type(key) => self.type_key(c, key),
            Paste(text) => self.paste(c, text),
            Picture => {
                if let Some(agent) = c.agent().filter(|_| c.mode == Mode::Insert) {
                    return vec![Effect::Picture(agent.into())];
                }
            }
            Submit(how) => match self.submit(c, how) {
                Ok(effect) => return effect.into_iter().collect(),
                Err(why) => c.say(why),
            },
            StartSpeech(agent) => self.begin_dictation(agent),
            DropSpeech => self.cancel_dictation(),
        }
        Vec::new()
    }

    fn editable(&self, c: &Common) -> Result<&Message, String> {
        let m = self
            .picked_message()
            .ok_or("j k pick a message, then e edits it")?;
        let id = m.id;
        if matches!(m.from, Address::Agent(_)) || m.firing.is_some() {
            return Err("only your own messages can be edited".into());
        }
        if !untaken(c).contains(&id) {
            return Err(format!("{id} has been seen; it can no longer be edited"));
        }
        if !m.images.is_empty() {
            return Err(format!("{id} has a picture; it cannot be edited yet"));
        }
        Ok(m)
    }

    fn edit(&mut self, c: &mut Common) {
        let Some(agent) = c.agent() else { return };
        if self.editing(c).is_some() {
            self.enter_box(c, true);
            return;
        }
        let (id, text) = match self.editable(c) {
            Ok(m) => (m.id, m.body.clone()),
            Err(why) => return c.say(why),
        };
        let draft = self.drafts.entry(agent.into()).or_default();
        if !draft.letter.text.trim().is_empty() {
            return c.say("the box has a draft; send or clear it first");
        }
        // A refusal would put the text in flight in front of the edit.
        if draft.sending.is_some() {
            return c.say("still sending this draft");
        }
        self.composer.editor.forget_draft();
        self.composer.editor.at = end_cursor(&text);
        draft.letter.text = text;
        self.reader.target = Target::Edit(agent.into(), id);
        self.reader.follow = true;
        self.enter_box(c, true);
    }

    pub fn can_edit(&self, c: &Common) -> bool {
        !c.agent().is_some_and(|agent| self.send_pending(agent)) && self.editable(c).is_ok()
    }

    pub fn editing(&self, c: &Common) -> Option<MessageId> {
        self.reader.editing(c.agent()?)
    }

    /// Esc drops the edit, but not a speech preview already displayed over its text.
    fn let_go(&mut self) {
        if let Target::Edit(agent, _) = std::mem::take(&mut self.reader.target) {
            if let Some(d) = self.drafts.get_mut(&agent) {
                if !d.speech.as_ref().is_some_and(|s| s.preview.is_some()) {
                    d.letter.text.clear();
                }
            }
            self.composer.editor.forget_draft();
            self.composer.top = 0;
        }
        self.reader = Reader {
            scroll: self.reader.scroll,
            ..Reader::default()
        };
        self.stop_looking();
    }

    /// Writing always has a plain fallback; stepping down onto Vim's keys needs a working editor.
    fn enter_box(&mut self, c: &mut Common, writing: bool) -> bool {
        let Some(agent) = c.agent() else { return false };
        if !self.composer.editor.activate() && !writing {
            self.composer.report(c);
            return false;
        }
        if !writing {
            self.reader.select(None);
        }
        self.reader.query = None;
        self.stop_looking();
        let draft = self.drafts.entry(agent.to_owned()).or_default();
        self.composer.editor.enter(&mut draft.letter.text, writing);
        c.mode = Mode::Insert;
        self.composer.report(c);
        true
    }

    // The one microphone stays with its originating draft. Only a preview continues the session.
    fn take_speech(&mut self) -> Option<(&String, &mut Draft, Speech)> {
        self.drafts.iter_mut().find_map(|(agent, d)| {
            let speech = d.speech.take()?;
            Some((agent, d, speech))
        })
    }

    fn begin_dictation(&mut self, agent: String) {
        self.reader.query = None;
        self.stop_looking();
        self.take_speech();
        let d = self.drafts.entry(agent).or_default();
        d.speech = Some(Speech {
            base: d.letter.text.clone(),
            preview: None,
        });
    }

    pub fn dictation_preview(&mut self, text: String) {
        if let Some((_, d, mut speech)) = self.take_speech() {
            d.letter.text = speech.with(&text);
            speech.preview = Some(text);
            d.speech = Some(speech);
        }
    }

    fn cancel_dictation(&mut self) {
        if let Some((_, d, speech)) = self.take_speech() {
            d.letter.text = speech.base;
        }
    }

    /// Settle in the originating draft, even when the pane now shows someone else.
    pub fn finish_dictation(
        &mut self,
        c: &mut Common,
        result: Result<String, String>,
    ) -> Option<String> {
        let (agent, d, s) = self.take_speech()?;
        let words = match &result {
            Ok(text) => text,
            Err(why) => {
                c.say(why);
                s.preview.as_ref()?
            }
        };
        d.letter.text = s.with(words);
        if !c.status().is_some_and(|a| a.id == *agent) {
            return result.is_ok().then(|| agent.clone());
        }
        self.reader.select(None);
        self.composer.editor.forget_draft();
        self.enter_box(c, false);
        if !self.composer.editor.on {
            c.mode = Mode::Normal;
        }
        None
    }

    /// j from the newest message or no selection hands the keys to the Vim box if available.
    fn down_into_box(&mut self, c: &mut Common) -> bool {
        (self.picked().is_none() || self.picked() == self.newest_pickable())
            && self.enter_box(c, false)
    }

    pub fn vim_idle(&self) -> bool {
        self.composer.editor.idle()
    }

    pub fn vim_mode(&self) -> Option<&str> {
        self.composer
            .editor
            .on
            .then_some(self.composer.editor.mode.as_str())
    }

    #[cfg(test)]
    pub fn without_nvim(&mut self) {
        self.composer.editor = Editor::plain();
    }

    fn newest_pickable(&self) -> Option<MessageId> {
        self.history.candidates(None, false).next().map(|m| m.id)
    }

    pub fn picked(&self) -> Option<MessageId> {
        self.reader.picked()
    }
    fn picked_message(&self) -> Option<&Message> {
        self.history.get(self.picked()?)
    }
    pub fn search(&self) -> Option<&str> {
        self.reader.query.as_deref()
    }
    pub fn searching_earlier(&self) -> bool {
        matches!(self.history.paging, Paging::Loading { then: Some(_), .. })
    }
    fn stop_looking(&mut self) {
        if let Paging::Loading { then, .. } = &mut self.history.paging {
            *then = None;
        }
    }

    fn search_step(&mut self, c: &mut Common, newer: bool, times: usize) {
        let before = self.picked_message().map_or(u64::MAX, Message::number);
        self.step_search(
            c,
            newer,
            SearchStep {
                before,
                remaining: times.max(1),
            },
        );
    }

    fn step_search(&mut self, c: &mut Common, newer: bool, mut step: SearchStep) {
        let Some(query) = &self.reader.query else {
            return;
        };
        let needle = search_needle(query);
        if needle.is_empty() {
            return;
        }
        if let Paging::Loading { then, .. } = &mut self.history.paging {
            *then = (!newer).then_some(step);
            return;
        }
        // A narrow layout can hide a formula or flatten a table. Search both it and the wide layout.
        let matches = |m: &&Message| {
            let at_width = |w| {
                let (rows, _, kept) = markdown::rows_cut(&m.body, w);
                shown_text(&rows, &kept, |_, _, _| {}).contains(&needle)
            };
            let w = self.drawn_width;
            w != 0 && w != SEARCH_WIDTH && at_width(w) || at_width(SEARCH_WIDTH)
        };
        let hits = self
            .history
            .candidates(Some(step.before), newer)
            .filter(matches);
        for m in hits.take(step.remaining) {
            self.reader.select(Some(m.id));
            self.reader.follow = false;
            step.before = m.number();
            step.remaining -= 1;
        }
        if step.remaining == 0 || (!newer && self.history.request(Some(step))) {
            return;
        }
        c.say(if newer {
            "no newer match".into()
        } else if step.before == u64::MAX {
            format!(
                "no match for '{}'",
                self.reader.query.as_deref().unwrap_or_default()
            )
        } else {
            "no older match".into()
        });
    }

    /// The first press picks the lowest visible message. Subsequent presses step to the next one, skipping notices.
    fn pick(&mut self, by: isize) {
        let origin = self.picked_message().map(Message::number);
        let next = self
            .history
            .candidates(origin, origin.is_some() && by > 0)
            .find(|m| origin.is_some() || self.viewed.ids.contains(&m.id));
        self.reader.select(next.map(|m| m.id).or(self.picked()));
    }

    /// A click outside the composer leaves it without changing the draft, then picks the clicked message.
    fn pick_at(&mut self, c: &mut Common, id: MessageId) {
        self.stop_looking();
        if !self.history.get(id).is_some_and(|m| !m.notice) {
            return;
        }
        if c.mode == Mode::Insert {
            self.leave_box(c);
        }
        // An edit stays tied to its message, just as it does on Esc then k.
        self.reader.select(Some(id));
    }

    /// Close the composer from any Vim mode, leaving this agent's draft as it is.
    fn leave_box(&mut self, c: &mut Common) {
        if let Some(draft) = c.agent().and_then(|agent| self.drafts.get_mut(agent)) {
            self.composer
                .editor
                .keys(&mut draft.letter.text, "<C-\\><C-n>");
            self.composer.report(c);
        }
        c.mode = Mode::Normal;
        self.composer.emoji = Pick::default();
        self.reader.follow = false;
    }

    /// Down (`by` > 0) moves toward the newest.
    fn scroll_by(&mut self, by: isize) {
        self.reader.reveal = false;
        self.reader.follow = false;
        if by == isize::MAX {
            self.reader.select(None);
        }
        self.reader.scroll = match by {
            isize::MIN => usize::MAX / 2,
            isize::MAX => 0,
            by if by > 0 => self.reader.scroll.saturating_sub(by as usize),
            by => self.reader.scroll.saturating_add(by.unsigned_abs()),
        };
    }

    fn submit(&mut self, c: &mut Common, how: Submit) -> Result<Option<Effect>, String> {
        let Some(agent) = c.agent().map(str::to_owned) else {
            c.mode = Mode::Normal;
            return Ok(None);
        };
        let Some(draft) = self.drafts.get_mut(&agent) else {
            return Ok(None);
        };
        let text = &mut draft.letter.text;
        if how == Submit::Enter && self.composer.accept_enter(c, text) {
            return Ok(None);
        }
        let edit = self.reader.editing(&agent);
        if let Some(setting) = Setting::of(text).filter(|_| edit.is_none()) {
            // As with Esc, stop writing before forgetting the buffer: a command leaves nothing to undo.
            self.composer.editor.keys(text, "<C-\\><C-n>");
            text.clear();
            self.composer.fresh();
            self.reader.follow = false;
            c.mode = Mode::Normal;
            self.composer.report(c);
            return choose(c, setting).map(Some);
        }
        let effect = draft.deliver(c, agent, how == Submit::Hold, &mut self.reader)?;
        if effect.is_some() {
            self.composer.fresh();
        }
        Ok(effect)
    }

    pub fn send_pending(&self, agent: &str) -> bool {
        self.drafts.get(agent).is_some_and(|d| d.sending.is_some())
    }

    pub fn finish_send(&mut self, c: &Common, agent: &str, sent: bool) -> bool {
        let Some(target) = self.drafts.get_mut(agent).and_then(|d| d.settle(sent)) else {
            return false;
        };
        if c.agent() == Some(agent) {
            if sent {
                self.seen.mark = if c.status().is_some_and(|a| a.unseen > 0) {
                    UnreadMark::Dismissed
                } else {
                    UnreadMark::Off
                };
                self.reader.scroll = 0;
            } else {
                self.composer.editor.forget_draft();
                if let (Target::None, Target::Picked(id)) = (&self.reader.target, &target) {
                    self.reader.target = Target::Picked(*id);
                }
            }
        }
        // The app explains that a refused edit is now an ordinary draft.
        !sent && matches!(target, Target::Edit(..))
    }

    /// The clipboard's picture, read for the draft to `agent`: its label goes in at the cursor. A number is not
    /// used twice in one draft, so undoing a deleted label brings back the picture it stood for; nor is the
    /// number of a picture held by a send in flight, which a refusal brings back into this draft.
    pub fn attach(&mut self, c: &mut Common, agent: &str, picture: Picture) {
        if c.agent() != Some(agent) {
            // Read for a draft no longer shown: there is no cursor to put its label at.
            let _ = std::fs::remove_file(&picture.path);
            return;
        }
        let d = self.drafts.entry(agent.into()).or_default();
        // Undo may restore a missing label; a refusal may restore an entire letter. Reserve both sets.
        let held = d.sending.iter().flat_map(|(letter, _)| &letter.pictures);
        let number = held
            .chain(&d.letter.pictures)
            .map(|(n, _)| *n)
            .max()
            .unwrap_or(0)
            + 1;
        d.letter.pictures.push((number, picture));
        self.composer
            .paste(&mut d.letter.text, &picture::label(number));
        self.composer.report(c);
    }

    fn emoji_offer(&self, c: &Common) -> Option<Offer> {
        let text = &self.drafts.get(c.agent()?)?.letter.text;
        self.composer.offer(text, c)
    }

    pub(super) fn offers_emoji(&self, c: &Common) -> bool {
        self.emoji_offer(c).is_some()
    }

    pub(super) fn picked_offer(&self, c: &Common) -> Option<Offer> {
        (!self.composer.emoji.is_default())
            .then(|| self.emoji_offer(c))
            .flatten()
    }

    pub(super) fn after_emoji(&mut self, c: &Common, before: &Offer) {
        let after = self.emoji_offer(c);
        self.composer.emoji.after(before, after.as_ref());
    }

    fn step_emoji(&mut self, c: &Common, back: bool) -> bool {
        let Some(offer) = self.emoji_offer(c) else {
            return false;
        };
        self.composer.emoji.step(&offer, back);
        true
    }

    /// A key typed into the draft for the agent shown.
    fn type_key(&mut self, c: &mut Common, key: KeyEvent) {
        let Some(agent) = c.agent() else {
            c.mode = Mode::Normal;
            return;
        };
        let d = self.drafts.entry(agent.into()).or_default();
        if let Some(up) = self.composer.key(c, &mut d.letter.text, key) {
            c.mode = Mode::Normal;
            self.reader.follow = false;
            if up {
                self.reader
                    .select(self.picked().or_else(|| self.newest_pickable()));
                self.reader.reveal = self.picked().is_some();
            }
        }
    }

    /// Text pasted in one go, while writing.
    fn paste(&mut self, c: &mut Common, text: &str) {
        if c.mode != Mode::Insert {
            return;
        }
        if let Some(agent) = c.agent() {
            let draft = self.drafts.entry(agent.to_owned()).or_default();
            self.composer.paste(&mut draft.letter.text, text);
            self.composer.report(c);
        }
    }

    pub(super) fn draw(&mut self, c: &Common, screen: &mut Frame, area: Rect) -> Targets {
        if area.is_empty() {
            self.viewed = Viewed::default();
            return Targets::default();
        }
        let layout = Layout::new(self, c, area.width.into());
        let frame = layout.frame(screen, area);
        // Scrolling, a one-shot reveal, and asking for history depend on what *actually fit*.
        self.reader.reveal = false;
        self.reader.scroll = frame.scroll;
        self.drawn_width = frame.text_width;
        self.viewed = frame.viewed;
        if frame.need_older {
            self.history.request(None);
        }
        frame.targets
    }

    /// The rows below the body: a gap, the agent's status, and the input box (with a cursor relative to the box).
    pub fn below(
        &mut self,
        c: &Common,
        width_: usize,
        height: usize,
        now: u64,
    ) -> (Vec<Vec<Line<'static>>>, Option<Position>) {
        let (off, col) = column(width_);
        let replying = c.mode == Mode::Insert && self.picked().is_some();
        let mut status = indicator(c, col, now, replying);
        for row in &mut status {
            row.spans.insert(0, Span::raw(" ".repeat(off)));
        }
        let max = (height / 3).clamp(1, INPUT_ROWS);
        let (input, cursor, top) = self.input(c, width_, max);
        self.composer.top = top;
        let mut gap = vec![Line::raw("")];
        if let Some(row) = self.emoji_row(c, off, col) {
            // Spend the conversation's last row, or its gap if there is no conversation room left.
            // Keep the input (including its wrapped rows and cursor) in exactly the same rectangle.
            if height <= 3 + status.len() + input.len() {
                gap.clear();
            }
            status.push(row);
        }
        (vec![gap, status, input], cursor)
    }

    fn emoji_row(&self, c: &Common, off: usize, cols: usize) -> Option<Line<'static>> {
        let offer = self.emoji_offer(c)?;
        let (at, selected) = self.composer.emoji.at(&offer);
        let cells = |item: &Item| width(item.glyph) + 1 + width(item.name);
        let picked = Style::new().add_modifier(Modifier::REVERSED);
        let mut spans = vec![Span::raw(" ".repeat(off))];
        let Some(mut room) = cols.checked_sub(cells(selected)) else {
            // In a sliver of a pane show the selected glyph, not a cut-off name or an invisible pick.
            spans.push(Span::styled(selected.glyph, picked));
            return (cols >= width(selected.glyph)).then(|| Line::from(spans));
        };
        let mut start = at;
        // Scroll the row just enough to keep the selected whole item in view.
        for item in offer.items().rev().skip(offer.len() - at) {
            let Some(left) = room.checked_sub(cells(item) + 2) else {
                break;
            };
            room = left;
            start -= 1;
        }
        let mut room = cols;
        for (i, item) in offer.items().enumerate().skip(start) {
            let gap = if i == start { 0 } else { 2 };
            let Some(left) = room.checked_sub(cells(item) + gap) else {
                break;
            };
            room = left;
            if gap > 0 {
                spans.push(Span::raw("  "));
            }
            let label = format!("{} {}", item.glyph, item.name);
            spans.push(if i == at {
                Span::styled(label, picked)
            } else {
                Span::raw(label)
            });
        }
        Some(Line::from(spans))
    }

    /// The newest selection borrows the reserved gap below the conversation for its bottom edge.
    pub fn gap(&self, width: usize) -> Line<'static> {
        let (off, col) = column(width);
        if off > 0
            && self.reader.scroll == 0
            && self
                .picked()
                .is_some_and(|id| Some(id) == self.history.newest())
        {
            selection_edge(off, col, '╰', '╯')
        } else {
            Line::raw("")
        }
    }

    fn input(&self, c: &Common, pane_width: usize, max: usize) -> (Lines, Option<Position>, usize) {
        let (off, col) = column(pane_width);
        let boxed = col >= 5;
        let inner = if boxed { col - 4 } else { col };
        let agent = c.agent().unwrap_or("nobody");
        let d = self.drafts.get(agent);
        let text = d.map_or("", |d| d.letter.text.as_str());
        let writing = c.mode == Mode::Insert;
        let live = writing
            || matches!(c.mode, Mode::Dictate { .. }) && d.is_some_and(|d| d.speech.is_some());
        let (border, ink) = if live {
            (GREEN, Style::new())
        } else {
            (DIM, DIM)
        };
        let (mut rows, caret, top) = if writing && self.composer.editor.on && inner > 0 {
            self.composer.vim_rows(text, inner, max)
        } else if live {
            let mut wrapped = wrap(text, inner);
            // A full last row has no cell for a writing cursor; speech has no cursor to make room for.
            if writing && inner > 0 && wrapped.last().is_some_and(|s| width(s) >= inner) {
                wrapped.push(String::new());
            }
            let skip = wrapped.len().saturating_sub(max);
            let rows: Lines = wrapped
                .into_iter()
                .skip(skip)
                .map(|s| Line::raw(fit(&s, inner)))
                .collect();
            let caret = rows
                .last()
                .filter(|_| writing)
                .map(|r| (r.width(), rows.len() - 1));
            (rows, caret, self.composer.top)
        } else {
            let hint = match text.trim() {
                "" => format!("i to write to {agent}"),
                s => s.replace('\n', " ⏎ "),
            };
            (
                vec![Line::from(Span::styled(fit(&hint, inner), ink))],
                None,
                self.composer.top,
            )
        };
        let cursor = caret.filter(|_| inner > 0).map(|(x, y)| {
            let x = if boxed {
                off + 2 + x.min(inner)
            } else {
                x.min(inner - 1)
            };
            Position::new(x as u16, (y + usize::from(boxed)) as u16)
        });
        if boxed {
            let pad = Span::raw(" ".repeat(off));
            let edge = |ends: (char, char), label: Option<String>| {
                let (left, right) = ends;
                let mut spans = vec![pad.clone(), Span::styled(left.to_string(), border)];
                if let Some(label) = label.filter(|_| col >= 16) {
                    spans.extend([
                        Span::styled("─ ", border),
                        Span::styled(fit(&label, col - 6), ink),
                        Span::styled(" ", border),
                    ]);
                }
                let fill = off + col - 1 - span_width(&spans);
                spans.push(Span::styled(format!("{}{right}", "─".repeat(fill)), border));
                Line::from(spans)
            };
            for row in &mut rows {
                let fill = " ".repeat(inner.saturating_sub(span_width(&row.spans)));
                row.spans
                    .splice(..0, [pad.clone(), Span::styled("│ ", border)]);
                row.spans.push(Span::styled(format!("{fill} │"), border));
            }
            let title = self
                .picked_message()
                .filter(|_| writing)
                .map(|m| match self.editing(c) {
                    Some(id) => format!("editing {id}"),
                    None => format!("reply to {}", preview(m)),
                });
            let pictures = d.and_then(|d| d.letter.caption(col.saturating_sub(6)));
            rows.insert(0, edge(('╭', '╮'), title));
            rows.push(edge(('╰', '╯'), pictures));
        }
        (rows, cursor, top)
    }
}

impl Composer {
    /// A Vim row retains its source bytes: selection and cursor refer to those bytes, not display columns.
    fn vim_rows(
        &self,
        draft: &str,
        cols: usize,
        max: usize,
    ) -> (Lines, Option<(usize, usize)>, usize) {
        let known = self.editor.holds(draft);
        let (line, byte) = if known {
            self.editor.at
        } else {
            end_cursor(draft)
        };
        let mut wrapped = Vec::new();
        let mut caret = (0, 0);
        for (r, source) in draft.split('\n').enumerate() {
            for (start, end) in wrap_ranges(source, cols) {
                let Some(segment) = source.get(start..end) else {
                    continue;
                };
                if r == line && start <= byte {
                    let pos = segment.floor_char_boundary((byte - start).min(segment.len()));
                    let before = clean(segment.get(..pos).unwrap_or_default());
                    caret = (Span::raw(before).width(), wrapped.len());
                }
                wrapped.push((r, start, segment));
            }
            // Only insert/replace asks for an extra empty cursor cell after a full line.
            if r == line && byte >= source.len() && caret.0 >= cols && self.editor.writing() {
                caret = (0, wrapped.len());
                wrapped.push((r, source.len(), ""));
            }
        }
        let top = self.top.clamp(
            (caret.1 + 1).saturating_sub(max),
            caret.1.min(wrapped.len().saturating_sub(max)),
        );
        let rows = wrapped
            .into_iter()
            .skip(top)
            .take(max)
            .map(|(line, from, text)| {
                Line::from(styled_chars(text.char_indices().map(|(at, ch)| {
                    let mut ch = shown(ch);
                    if width(ch.encode_utf8(&mut [0; 4])) > cols {
                        ch = '…';
                    }
                    let mut style = Style::new();
                    if known && self.editor.selected(line, from + at) {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    (ch, style)
                })))
            })
            .collect();
        (rows, Some((caret.0, caret.1 - top)), top)
    }
}

/// Widths and status facts shared by every block in one layout.
struct Layout<'a> {
    talk: &'a Talk,
    c: &'a Common,
    off: usize,
    col: usize,
    gutter: usize,
    text: usize,
    open: Vec<MessageId>,
    untaken: Vec<MessageId>,
}

impl<'a> Layout<'a> {
    fn new(talk: &'a Talk, c: &'a Common, width: usize) -> Self {
        let (off, col) = column(width);
        let gutter = usize::from(col >= 3) + usize::from(col >= 5);
        let blocked = c.status().into_iter().flat_map(|s| &s.blocked);
        Self {
            talk,
            c,
            off,
            col,
            gutter,
            text: col - 2 * gutter,
            open: blocked.filter_map(|s| s.parse().ok()).collect(),
            untaken: untaken(c),
        }
    }

    fn aside(&self, text: String, style: Style) -> Row {
        Row::of(vec![
            Span::raw(" ".repeat(self.off + self.gutter)),
            Span::styled(text, style),
        ])
    }

    fn rule(&self, label: String, style: Style) -> Row {
        let fill = self.col.saturating_sub(width(&label));
        let rule = format!(
            "{}{label}{}",
            "─".repeat(fill / 2),
            "─".repeat(fill - fill / 2)
        );
        Row::of(Line::styled(
            format!("{}{}", " ".repeat(self.off), fit(&rule, self.col)),
            style,
        ))
    }

    fn blocks(&self) -> Vec<Block> {
        let messages = &self.talk.history.messages;
        let agent = self.c.agent();
        if messages.is_empty() || agent.is_none() {
            let lines = match agent {
                Some(id) => vec![fit(
                    &format!("Nothing between you and {id} yet."),
                    self.text,
                )],
                None => wrap(
                    "No agent selected. Choose one in the agents pane, or J/K.",
                    self.text,
                ),
            };
            return vec![Block {
                rows: lines.into_iter().map(|s| self.aside(s, DIM)).collect(),
                ..Block::default()
            }];
        }
        let count = self.c.status().map_or(0, |a| a.unseen);
        let unread = agent.and_then(|a| self.talk.seen.mark.first(messages, a, count));
        let (mut base, mut day, mut above) = (0, None, None);
        let mut blocks = Vec::with_capacity(messages.len());
        let mut below_pick = false;
        for m in messages.values() {
            let mut b = Block {
                base,
                id: Some(m.id),
                hit: (!m.notice).then_some(m.id),
                ..Block::default()
            };
            let time = local_time(m.at);
            // Compare full dates although the divider doesn't print the year.
            let date = time.as_ref().map(|t| t.date()).filter(|d| Some(*d) != day);
            if base > 0 && (date.is_some() || unread == b.id) {
                b.rows.push(Row::default());
            }
            if let Some(d) = date {
                b.rows
                    .push(self.rule(format!(" {} ", d.strftime("%a %-d %b")), DIM));
                day = Some(d);
            }
            if unread == b.id {
                b.rows.push(self.rule(" new ".into(), RED));
            }
            // The gap alone copies as an empty line; rules and outline ink don't copy.
            b.rows.push(Row::default().kept(0..0, Join::Line));
            b.leading = b.rows.len();
            let time = time.map_or_else(|| "--:--".into(), |t| t.strftime("%H:%M").to_string());
            self.message(&mut b, m, &time, above);
            if below_pick {
                if let Some(row) = b.rows.first_mut() {
                    row.line = selection_edge(self.off, self.col, '╰', '╯');
                }
            }
            below_pick = self.off > 0 && b.id == self.talk.picked();
            if below_pick {
                self.outline(&mut b);
            }
            above = b.hit.or(above);
            base += b.rows.len();
            blocks.push(b);
        }
        blocks
    }

    fn message(&self, b: &mut Block, m: &Message, time: &str, above: Option<MessageId>) {
        if m.notice {
            let text = fit(&format!("{time}  {}", m.body), self.text);
            let len = width(&text);
            b.rows.push(
                self.aside(text, DIM.add_modifier(Modifier::ITALIC))
                    .kept(0..len, Join::Line),
            );
            return;
        }
        let from_agent = matches!(&m.from, Address::Agent(id) if Some(id.as_str()) == self.c.agent())
            && m.firing.is_none();
        let colour = if m.firing.is_some() {
            YELLOW
        } else if from_agent {
            GREEN
        } else {
            BLUE
        };
        let picked = self.talk.picked() == b.id;
        let narrow = picked && self.off == 0;
        if let Some(reply) = m.reply_to.filter(|r| Some(*r) != above) {
            let quote = self
                .talk
                .history
                .get(reply)
                .map_or_else(|| format!("re {reply}"), preview);
            b.rows.push(Row::of(Span::styled(
                fit(&format!("╭ {quote}"), self.text),
                DIM,
            )));
        }
        let mut name = colour.patch(BOLD);
        if narrow {
            name = name.add_modifier(Modifier::REVERSED);
        }
        b.rows.push(self.header(m, time, from_agent, name));
        b.markdown = b.rows.len();
        let (mut rows, links, kept) = markdown::rows_cut(&m.body, self.text);
        b.links = links;
        b.marked = self
            .talk
            .search()
            .filter(|_| picked)
            .and_then(|q| mark_matches(&mut rows, &kept, q));
        for (spans, cut) in rows.into_iter().zip(kept) {
            let len = span_width(&spans);
            b.rows.push(Row {
                line: Line::from(spans),
                copy: cut.map(|(skip, join)| (skip.min(len)..len, join)),
            });
        }
        for img in &m.images {
            let label = picture::words(img.number, &img.media_type, img.bytes);
            b.rows.push(Row::of(Span::styled(
                fit(&format!("▸ {label}"), self.text),
                DIM,
            )));
        }
        let bar = match (self.gutter, narrow) {
            (0, _) => "",
            (_, true) => "█",
            _ => "▎",
        };
        let prefix = [
            Span::raw(" ".repeat(self.off)),
            Span::styled(bar, colour),
            Span::raw(if self.gutter == 2 { " " } else { "" }),
        ];
        for row in b.rows.iter_mut().skip(b.leading) {
            row.line.spans.splice(..0, prefix.clone());
        }
    }

    fn header(&self, m: &Message, time: &str, from_agent: bool, name: Style) -> Row {
        let flag = match (from_agent, m.blocker, m.edits.is_some()) {
            (true, true, _) if self.open.contains(&m.id) => ("  asks you, waiting", RED),
            (true, true, _) => ("  asked you", DIM),
            (false, _, true) if self.untaken.contains(&m.id) => ("  edited · not yet seen", DIM),
            (false, _, false) if self.untaken.contains(&m.id) => ("  not yet seen", DIM),
            (_, _, true) => ("  edited", DIM),
            _ => ("", DIM),
        };
        let mut room = self.text;
        let mut next = |s: &str, style| {
            let label = fit(s, room);
            room -= width(&label);
            Span::styled(label, style)
        };
        let mut spans = vec![next(&sender(m), name), next(&format!("  {time}"), DIM)];
        let named = span_width(&spans);
        spans.push(next(flag.0, flag.1));
        let id = m.id.to_string();
        if self.col + 2 * self.off >= IDS_FROM && room >= 2 + width(&id) {
            spans.push(Span::raw(" ".repeat(room - width(&id))));
            spans.push(Span::styled(id, DIM));
        }
        Row::of(spans).kept(0..named, Join::Line) // Name and time, not the flag or id.
    }

    /// The outline borrows the margins and the two gaps; it never inserts a row or rewraps a word.
    fn outline(&self, block: &mut Block) {
        let (before, body) = block.rows.split_at_mut(block.leading);
        if let Some(row) = before.last_mut() {
            row.line = selection_edge(self.off, self.col, '╭', '╮');
        }
        let left = Span::raw(format!("{}│", " ".repeat(self.off - 1)));
        for row in body {
            let fill = (self.off + self.col).saturating_sub(span_width(&row.line.spans));
            if let Some(span) = row.line.spans.first_mut() {
                *span = left.clone();
            }
            row.line
                .spans
                .push(Span::raw(format!("{}│", " ".repeat(fill))));
        }
    }

    fn frame(&self, screen: &mut Frame, area: Rect) -> TalkFrame {
        let blocks = self.blocks();
        let total = blocks.last().map_or(0, |b| b.range().end);
        let pick = self.talk.picked();
        let picked = blocks.iter().find(|b| b.id.is_some() && b.id == pick);
        let window = self.talk.reader.window(
            total,
            area.height.into(),
            self.c.mode == Mode::Insert,
            picked,
            self.off > 0,
        );
        let top = usize::from(area.bottom()) - window.len();
        let body = Rect::new(area.x, top as u16, area.width, window.len() as u16);
        let origin = usize::from(area.x) + self.off + self.gutter;
        let mut targets = Targets {
            area: body,
            first: window.start,
            ..Targets::default()
        };
        let mut viewed = Viewed::default();
        let mut lines = Vec::with_capacity(window.len());
        // Revealing the first message can leave its date rule above the viewport. Still page back.
        let near_top = window.start == 0
            || picked.is_some_and(|b| b.base == 0 && window.start <= b.range().start);
        let scroll = total - window.end;
        for b in blocks {
            let r = b.range();
            let outlined = b.id.is_some() && b.id == pick && self.off > 0;
            let edge = usize::from(outlined);
            if let Some(id) = b.hit {
                let hit = r.start.saturating_sub(edge)..r.end + edge;
                if hit.start < window.end && hit.end > window.start {
                    targets.hits.push((hit, id));
                }
            }
            // The last block lends its bottom edge to the reserved gap below this rectangle.
            if outlined && r.end == total && scroll == 0 {
                targets.area.height += 1;
            }
            if r.end <= window.start || b.base >= window.end {
                continue;
            }
            if self.c.shown && r.start < window.end {
                viewed.ids.extend(b.id);
            }
            for mut link in b.links {
                let y = b.base + b.markdown + link.row;
                if window.contains(&y) {
                    link.row = top + y - window.start;
                    link.col += origin;
                    targets.links.push(link);
                }
            }
            for (y, row) in (b.base..).zip(b.rows).filter(|(y, _)| window.contains(y)) {
                if let Some((cols, join)) = row.copy {
                    // Empty gaps have no cells; all copyable text begins at the shared text origin.
                    targets.cuts.push(Cut {
                        row: top + y - window.start,
                        from: origin + cols.start,
                        to: origin + cols.end,
                        join,
                    });
                }
                lines.push(row.line);
            }
        }
        screen.render_widget(Paragraph::new(lines), body);
        let newest = self.talk.history.newest();
        viewed.end = scroll == 0
            && self.c.status().is_some()
            && newest.is_some_and(|id| viewed.ids.contains(&id));
        TalkFrame {
            viewed,
            targets,
            scroll,
            text_width: self.text,
            need_older: scroll > 0 && near_top,
        }
    }
}

impl Reader {
    /// Reveal an outline that fits, or the first match a third of the way down a too-tall message.
    fn window(
        &self,
        total: usize,
        height: usize,
        writing: bool,
        picked: Option<&Block>,
        inset: bool,
    ) -> Range<usize> {
        let len = height.min(total);
        let last = total - len;
        let mut start = last.saturating_sub(self.scroll);
        if let Some(b) = picked.filter(|_| self.reveal || writing && self.follow) {
            let r = b.range();
            let first = r.start.saturating_sub(usize::from(inset));
            let end = (r.end + usize::from(inset)).min(total);
            start = if end - first <= len {
                start.clamp(end.saturating_sub(len), first)
            } else {
                b.marked.map_or(first, |m| {
                    (b.base + b.markdown + m)
                        .saturating_sub(height / 3)
                        .clamp(first, end - len)
                })
            }
            .min(last);
        }
        start..start + len
    }
}

/// Opens the picker of the shown agent's model or effort; the pick is saved to its seat.
fn choose(c: &mut Common, setting: Setting) -> Result<Effect, String> {
    let seat = c
        .agent()
        .and_then(|id| id.parse().ok())
        .ok_or("no agent selected")?;
    if !c.in_tmux {
        return Err(format!("/{} needs tmux", setting.field()));
    }
    c.mode = Mode::Choosing;
    Ok(Effect::Choose {
        seat,
        setting,
        harness: c.status().map(|a| a.harness.clone()),
    })
}

fn span_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| width(&s.content)).sum()
}

fn column(width: usize) -> (usize, usize) {
    let pad = margin(width);
    (pad, width - 2 * pad)
}

fn selection_edge(off: usize, col: usize, left: char, right: char) -> Line<'static> {
    Line::raw(format!(
        "{}{left}{}{right}",
        " ".repeat(off - 1),
        "─".repeat(col)
    ))
}

/// A one-line preview for replies: sender, time, and the first visible bit of text.
fn preview(m: &Message) -> String {
    format!(
        "{} {}  {}",
        sender(m),
        clock(m.at),
        markdown::preview(&m.body)
    )
}

/// Who a message is shown as from. A firing is not a message from whoever set it: it is named as the schedule's.
fn sender(m: &Message) -> String {
    match &m.firing {
        Some(f) => format!("schedule {} (set by {})", f.schedule, m.from),
        None => m.from.to_string(),
    }
}

fn end_cursor(text: &str) -> (usize, usize) {
    (
        text.bytes().filter(|&b| b == b'\n').count(),
        text.rsplit('\n').next().map_or(0, str::len),
    )
}

/// His messages that the agent shown has not taken in yet.
fn untaken(c: &Common) -> Vec<MessageId> {
    let status = c.status();
    status.map_or_else(Vec::new, |s| {
        s.untaken.iter().filter_map(|id| id.parse().ok()).collect()
    })
}

/// The rows above the input: blocked, held or working.
fn indicator(c: &Common, width_: usize, now: u64, replying: bool) -> Vec<Line<'static>> {
    let Some(a) = c.status() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(open) = a.blocked.first() {
        let hint = if replying { "" } else { ": Enter answers" };
        rows.push(Line::styled(
            fit(&format!("● {} asks you ({open}){hint}", a.id), width_),
            RED,
        ));
    }
    if let Some(hold) = &a.hold {
        let left = countdown(hold.until.saturating_sub(now));
        let next = match hold.kept {
            0 => "next message goes first".to_owned(),
            kept => format!("{} it kept run first", super::messages(kept)),
        };
        rows.push(Line::styled(
            fit(&format!("held for {} {left}: {next}", hold.by), width_),
            YELLOW,
        ));
    }
    if let Some(w) = working(a, now) {
        rows.push(Line::from(vec![
            Span::styled("◐ working ", YELLOW),
            Span::styled(fit(&w, width_.saturating_sub(10)), DIM),
        ]));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::app::{App, Kind, Part};
    use crate::chat::fixtures::{alt, app, key, message, status, text, working};
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    // Test seam. Drawing to read the pick can scroll or request history; switching agents to
    // inspect an exact draft drops the edit and the selection. Neither is a passive observation.
    fn talk(a: &App) -> &Talk {
        let Part::Talk(t) = &a.part else {
            panic!("not a talk pane")
        };
        t
    }
    fn picked(a: &App) -> Option<MessageId> {
        talk(a).picked()
    }
    // A send or a fault hides the edit hint. Clearing either would change the draft being tested.
    fn editing(a: &App) -> Option<MessageId> {
        talk(a).editing(&a.common)
    }
    fn draft(a: &App, agent: &str) -> String {
        let t = talk(a);
        t.drafts
            .get(agent)
            .map(|d| d.letter.text.clone())
            .unwrap_or_default()
    }
    // A real draw changes which message the two-second seen clock is watching.
    fn below_new_line(a: &App) -> Option<String> {
        let rows = body_rows(a, 60);
        let mut rows = rows.iter();
        rows.find(|r| text(r).contains("─ new ─"))?;
        text(rows.nth(1)?)
            .split_whitespace()
            .last()
            .map(str::to_owned)
    }

    // A draw would clamp this offset and consume any one-shot request to reveal a selection.
    fn scroll_before_draw(a: &App) -> usize {
        let t = talk(a);
        t.reader.scroll
    }

    // Reading the terminal cannot tell whether a visible id was recorded for the next pick/seen tick.
    fn recorded_on_screen(a: &App, id: MessageId) -> bool {
        talk(a).viewed.ids.contains(&id)
    }

    // The terminal crops every row to its width. Check row budgets *before* that crop.
    fn body_rows(a: &App, cols: usize) -> Vec<Line<'static>> {
        Layout::new(talk(a), &a.common, cols)
            .blocks()
            .into_iter()
            .flat_map(|b| b.rows.into_iter().map(|r| r.line))
            .collect()
    }

    fn lower_rows(a: &mut App, cols: usize) -> Vec<Line<'static>> {
        let Part::Talk(t) = &mut a.part else {
            panic!("not a talk pane")
        };
        t.below(&a.common, cols, 12, 0)
            .0
            .into_iter()
            .flatten()
            .collect()
    }

    fn narrow_offer_between_keys(a: &mut App) {
        let Part::Talk(t) = &mut a.part else {
            panic!("not a talk pane")
        };
        t.drafts.get_mut("chief").unwrap().letter.text.push('c');
    }

    // The chooser hides in-flight state; probing it with another send would change that state.
    fn pending(a: &App, agent: &str) -> bool {
        talk(a).send_pending(agent)
    }

    // In chat NORMAL the cursor is always hidden, whether the lazy editor has started or not.
    fn editor_started(a: &App) -> bool {
        talk(a).vim_mode().is_some()
    }

    impl App {
        /// Choose the editor before entering the box; None means always use the plain box.
        pub(in crate::chat) fn test_box(&mut self, program: Option<std::path::PathBuf>) {
            if let Part::Talk(t) = &mut self.part {
                match program {
                    Some(path) => t.composer.editor = Editor::with_program(path),
                    None => t.without_nvim(),
                }
            }
        }
    }
    // End of the test seam. Everything below uses the app, not the talk part.

    fn receive(a: &mut App, messages: impl IntoIterator<Item = Message>) {
        let agent = a.common.agent().unwrap().to_owned();
        for m in messages {
            a.update(Update::Message(agent.clone(), m));
        }
    }

    fn statuses(a: &mut App, change: impl FnOnce(&mut Vec<atm_protocol::AgentStatus>)) {
        let mut agents = a.common.agents.clone();
        change(&mut agents);
        a.update(Update::Status(atm_protocol::StatusLine {
            agents,
            ..Default::default()
        }));
    }

    fn chief_status(a: &mut App, change: impl FnOnce(&mut atm_protocol::AgentStatus)) {
        statuses(a, |agents| {
            change(agents.iter_mut().find(|s| s.id == "chief").unwrap())
        });
    }

    fn switch(a: &mut App, agent: &str) {
        a.common.focus = Some(agent.into());
        a.switched();
    }

    fn leave_draft(a: &mut App, agent: &str, text: &str) {
        let previous = a.common.agent().unwrap().to_owned();
        if previous != agent {
            switch(a, agent);
        }
        a.key(key(KeyCode::Char('i')));
        a.paste(text);
        while a.common.mode == Mode::Insert {
            a.key(key(KeyCode::Esc));
        }
        if previous != agent {
            switch(a, &previous);
        }
    }

    type Terminal = ratatui::Terminal<ratatui::backend::TestBackend>;

    fn cell_style(style: Style) -> Style {
        ratatui::buffer::Cell::default().set_style(style).style()
    }

    fn lines(term: &Terminal) -> Vec<Line<'static>> {
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                let mut spans: Vec<Span> = Vec::new();
                let mut x = 0;
                while x < buf.area.width {
                    let cell = &buf[(x, y)];
                    let style = cell.style();
                    match spans.last_mut() {
                        Some(span) if span.style == style => {
                            span.content.to_mut().push_str(cell.symbol())
                        }
                        _ => spans.push(Span::styled(cell.symbol().to_owned(), style)),
                    }
                    x += width(cell.symbol()).max(1) as u16;
                }
                Line::from(spans)
            })
            .collect()
    }

    fn screen(a: &mut App, cols: usize, rows: u16) -> Vec<String> {
        lines(&drawn_at(a, cols as u16, rows))
            .iter()
            .map(|r| text(r).trim_end().to_owned())
            .collect()
    }

    /// Read the bordered box from a frame and express the terminal cursor relative to its top.
    fn input(a: &mut App, cols: usize, max_rows: usize) -> (Vec<Line<'static>>, Option<Position>) {
        use ratatui::backend::Backend;
        let mut t = drawn_at(a, cols as u16, (max_rows * 3) as u16);
        let rows = lines(&t);
        let top = rows
            .iter()
            .rposition(|r| text(r).trim_start().starts_with('╭'))
            .unwrap();
        let bottom = rows
            .iter()
            .rposition(|r| text(r).trim_start().starts_with('╰'))
            .unwrap();
        let at = t.backend_mut().get_cursor_position().unwrap();
        let cursor = (top..=bottom)
            .contains(&usize::from(at.y))
            .then(|| Position::new(at.x, at.y - top as u16));
        let mut rows = rows[top..=bottom].to_vec();
        for row in &mut rows {
            if row
                .spans
                .last()
                .is_some_and(|s| s.content.trim().is_empty())
            {
                row.spans.pop();
            }
        }
        (rows, cursor)
    }

    fn selected_emoji(a: &mut App, cols: u16) -> String {
        lines(&drawn_at(a, cols, 18))
            .iter()
            .flat_map(|r| &r.spans)
            .find(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .unwrap()
            .content
            .to_string()
    }

    fn fault(a: &App) -> String {
        let line = a.footer(160).0;
        let said = line.spans.last().unwrap();
        assert_eq!(said.style.fg, RED.fg, "{}", text(&line));
        said.content.trim().to_owned()
    }

    fn box_tag(a: &App) -> String {
        assert_eq!(a.common.mode, Mode::Insert);
        footer(a).split_whitespace().next().unwrap().to_owned()
    }

    fn headers(a: &mut App) -> Vec<String> {
        let limit = history_limit(a);
        // A short page has room for long edited-message flags; even the tall frame fits in a terminal buffer.
        let cols = if limit <= PAGE { 60 } else { 41 };
        screen(a, cols, (10 + limit * 4).min(1550) as u16)
            .iter()
            .filter(|r| r.contains("▎ "))
            .filter_map(|row| {
                let id = row.trim_end_matches('│').split_whitespace().last()?;
                id.parse::<MessageId>().ok().map(|n| n.to_string())
            })
            .collect()
    }

    fn history_limit(a: &App) -> usize {
        a.streams()
            .into_iter()
            .find_map(|s| match s {
                Stream::History(_, last) => Some(last),
                _ => None,
            })
            .unwrap()
    }

    /// Replay a short first page, then answer the reader's first request for more with the same page.
    fn complete_history(a: &mut App, messages: Vec<Message>) {
        receive(a, messages.clone());
        run_search(a, "zz-absent");
        let agent = a.common.agent().unwrap().to_owned();
        feed_history(a, &agent, history_limit(a), &messages);
        a.key(key(KeyCode::Esc));
    }

    fn offered(a: &mut App) -> bool {
        screen(a, 80, 18).iter().any(|r| r.contains("Enter emoji"))
    }

    fn help_rows(kind: Kind) -> Vec<String> {
        let mut a = app(kind);
        a.key(key(KeyCode::Char('?')));
        screen(&mut a, 104, 100)
            .into_iter()
            .map(|r| r.trim().to_owned())
            .collect()
    }
    #[test]
    fn drafts_are_kept_per_agent() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        for c in "hello".chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.common.focus = Some("reviewer".into());
        a.switched();
        a.key(key(KeyCode::Char('x')));
        a.common.focus = Some("chief".into());
        a.switched();
        assert_eq!(draft(&a, "chief"), "hello");
        assert_eq!(draft(&a, "reviewer"), "x");
        // Back on an agent, its draft shows even before writing again.
        a.key(key(KeyCode::Esc));
        // The box's one row of text, without its border.
        let contents = |a: &mut App| {
            let row = text(&input(a, 30, 3).0[1]);
            row.trim().trim_matches('│').trim().to_owned()
        };
        assert_eq!(contents(&mut a), "hello");
        a.common.focus = Some("reviewer".into());
        a.switched();
        assert_eq!(contents(&mut a), "x");
        a.key(key(KeyCode::Char('i')));
        a.key(ctrl('u'));
        a.key(key(KeyCode::Esc));
        assert_eq!(contents(&mut a), "i to write to reviewer");
    }

    #[test]
    fn plain_box_offers_on_paste_then_enter_takes_before_sending() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        a.paste("hello :musc");
        assert_eq!(draft(&a, "chief"), "hello :musc");
        let rows = screen(&mut a, 60, 18);
        assert!(rows.iter().any(|r| r == "  💪 muscle"));
        assert_eq!(selected_emoji(&mut a, 60), "💪 muscle");
        assert!(footer(&a).contains("Enter emoji"));
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), "hello 💪");
        assert!(!offered(&mut a));
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, params)] = sent.as_slice() else {
            panic!("expected a send");
        };
        assert_eq!(params.body, "hello 💪");
    }

    #[test]
    fn emoji_keys_wrap_reset_and_keep_whole_items_visible() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        type_text(&mut a, ":ta");
        let first = selected_emoji(&mut a, 60);
        a.key(key(KeyCode::Tab));
        let second = selected_emoji(&mut a, 60);
        let glyph = second.split_whitespace().next().unwrap();
        assert_ne!(first, second);
        a.key(key(KeyCode::BackTab));
        assert_eq!(selected_emoji(&mut a, 60), first);
        a.key(key(KeyCode::BackTab));
        let last = selected_emoji(&mut a, 60);
        assert_eq!(last, "📑 bookmark_tabs");
        assert_eq!(
            selected_emoji(&mut a, 3),
            last.split_whitespace().next().unwrap()
        );
        a.key(ctrl('n'));
        assert_eq!(selected_emoji(&mut a, 60), first);
        a.key(key(KeyCode::Tab));
        assert_eq!(selected_emoji(&mut a, 60), second);
        a.key(ctrl('p'));
        assert_eq!(selected_emoji(&mut a, 60), first);
        a.key(key(KeyCode::Tab));
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), glyph);
        type_text(&mut a, " :ta");
        a.key(key(KeyCode::Tab));
        a.key(key(KeyCode::Char('d')));
        assert_eq!(selected_emoji(&mut a, 60), "🎉 tada");
        type_text(&mut a, "a:");
        assert_eq!(draft(&a, "chief"), format!("{} 🎉", glyph));
    }

    #[test]
    fn a_pick_past_the_current_offer_shows_and_takes_its_first_item() {
        let mut plain = app(Kind::Talk);
        plain.key(key(KeyCode::Char('i')));
        plain.paste(":mus");
        plain.key(key(KeyCode::BackTab));
        assert!(
            emoji::offer(":musc", 5, true).unwrap().len()
                < emoji::offer(":mus", 4, true).unwrap().len()
        );
        // Simulate a draft change between keys: ordinary typing would reset the stale pick.
        narrow_offer_between_keys(&mut plain);
        assert_eq!(selected_emoji(&mut plain, 60), "💪 muscle");
        assert!(offered(&mut plain));
        plain.key(key(KeyCode::Enter));
        assert_eq!(draft(&plain, "chief"), "💪");

        let Some(mut a) = vim_app() else { return };
        type_text(&mut a, "ihello ");
        assert_eq!(enter_sends(&mut a).body, "hello");
        a.paste(":mus");
        a.key(key(KeyCode::BackTab)); // last of several items
        let offer = emoji::offer(":mus", 4, true).unwrap();
        let last = offer.items().next_back().unwrap();
        assert_eq!(
            selected_emoji(&mut a, 60),
            format!("{} {}", last.glyph, last.name)
        );
        // The refusal prepends the old text. On its next key Vim reloads that draft, not the old cursor.
        a.update(Update::Sent("chief".into(), Err("offline".into())));
        a.key(key(KeyCode::Char('c')));
        assert_eq!(draft(&a, "chief"), "hello :musc");
        assert!(footer(&a).contains("Enter emoji"));
        assert_eq!(selected_emoji(&mut a, 60), "💪 muscle");
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), "hello 💪");
    }

    #[test]
    fn emoji_does_not_steal_alt_enter_or_line_continuation() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        a.paste(":musc\\");
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), ":musc\n");
        a.paste(":ta");
        assert!(offered(&mut a));
        let sent = a.key(alt(KeyCode::Enter));
        let [Effect::Send(_, params)] = sent.as_slice() else {
            panic!("expected Alt-Enter to send");
        };
        assert_eq!(params.body, ":musc\n:ta");
        assert!(!params.blocker);
    }

    #[test]
    fn an_offer_borrows_conversation_space_or_its_gap_without_moving_the_draft() {
        use ratatui::backend::Backend;
        for (height, prefix) in [
            (5, ""),
            (7, "first draft row\n"),
            (8, "first draft row\n"),
            (18, "first draft row\n"),
        ] {
            let mut a = app(Kind::Talk);
            a.key(key(KeyCode::Char('i')));
            a.paste(&format!("{prefix}last :musc?"));
            let mut before = drawn(&mut a, height);
            let y = find(&before, "last :musc").1;
            assert_eq!(before.backend_mut().get_cursor_position().unwrap().y, y);
            a.key(key(KeyCode::Backspace));
            let mut after = drawn(&mut a, height);
            assert_eq!(find(&after, "last :musc").1, y);
            assert_eq!(after.backend_mut().get_cursor_position().unwrap().y, y);
            let first_y = if prefix.is_empty() {
                y
            } else {
                let first = find(&after, "first draft row");
                assert_eq!(find(&before, "first draft row"), first);
                first.1
            };
            assert_eq!(
                find(&after, "muscle").1 + 2,
                first_y,
                "directly above the box"
            );
        }
    }

    #[test]
    fn enter_sends_urgent_without_waiting_and_alt_enter_holds() {
        let mut a = app(Kind::Talk);
        a.common.focus = Some("reviewer".into());
        a.key(key(KeyCode::Char('i')));
        a.key(key(KeyCode::Char('x')));
        let Ok::<[Effect; 1], _>([Effect::Send(agent, p)]) = a.key(key(KeyCode::Enter)).try_into()
        else {
            panic!()
        };
        assert_eq!(agent, "reviewer");
        assert_eq!(
            (p.to.as_deref(), p.blocker, p.wait, p.reply_to),
            (Some("reviewer"), true, false, None)
        );
        assert_eq!(draft(&a, "reviewer"), "", "the box is empty at once");
        a.update(Update::Sent(agent, Ok("m1 sent to reviewer".into())));
        assert_eq!(draft(&a, "reviewer"), "");
        a.key(key(KeyCode::Char('y')));
        let Ok::<[Effect; 1], _>([Effect::Send(agent, p)]) = a.key(alt(KeyCode::Enter)).try_into()
        else {
            panic!()
        };
        assert_eq!(
            (p.to.as_deref(), p.blocker, p.wait),
            (Some("reviewer"), false, false)
        );
        a.update(Update::Sent(agent, Ok("m2 sent to reviewer".into())));
        // Nothing to send: nothing happens.
        assert!(a.key(key(KeyCode::Enter)).is_empty());
    }

    #[test]
    fn backslash_enter_continues_the_draft_until_plain_enter_sends_it() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        a.paste("first");
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(a.key(ctrl_j).is_empty());
        for _ in 0..2 {
            a.key(key(KeyCode::Char('\\')));
            assert!(a.key(key(KeyCode::Enter)).is_empty());
            assert_eq!(a.common.mode, Mode::Insert);
        }
        a.paste("last");
        let (input, cursor) = input(&mut a, 80, INPUT_ROWS);
        assert_eq!(input.len(), 5); // two borders and three draft rows
        assert!(text(&input[1]).contains("first") && text(&input[3]).contains("last"));
        assert_eq!(cursor, Some(Position::new(8, 3)));
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = sent.as_slice() else {
            panic!("expected a single multipart draft")
        };
        assert_eq!(p.body, "first\n\nlast");
    }

    #[test]
    fn the_cursor_wraps_to_a_blank_row_if_the_draft_fills_its_last_row() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        a.paste("a界b界");
        let (rows, cursor) = input(&mut a, 10, 3);
        assert_eq!(text(&rows[1]), "│ a界b界 │");
        assert_eq!(text(&rows[2]), "│        │");
        assert_eq!(cursor, Some(Position::new(2, 2)));
    }

    #[test]
    fn modified_enter_retains_its_old_send_behavior_even_after_backslash() {
        for modifiers in [KeyModifiers::ALT, KeyModifiers::SHIFT] {
            let mut a = app(Kind::Talk);
            a.key(key(KeyCode::Char('i')));
            a.paste("keep this slash\\");
            let sent = a.key(KeyEvent::new(KeyCode::Enter, modifiers));
            let [Effect::Send(_, p)] = sent.as_slice() else {
                panic!("expected a send")
            };
            assert_eq!(p.body, "keep this slash\\");
            assert_eq!(p.blocker, modifiers != KeyModifiers::ALT);
        }
    }

    fn choose(seat: &str, setting: Setting) -> Effect {
        Effect::Choose {
            seat: seat.parse().unwrap(),
            setting,
            harness: Some("claude".into()),
        }
    }

    /// What the picker says of a pick it saved and sent to chief's running agent.
    const APPLIED: &str = "saved, applies now: chief model claude-fable-5-2";

    fn chosen(result: Result<Option<&str>, &str>) -> Update {
        Update::SeatChosen(
            result
                .map(|said| said.map(str::to_owned))
                .map_err(str::to_owned),
        )
    }

    #[test]
    fn enter_on_a_bare_model_or_effort_opens_its_picker_and_sends_nothing() {
        for (text, setting) in [
            ("/model", Setting::Model),
            ("/effort", Setting::Effort),
            ("  /model \n", Setting::Model),
        ] {
            for enter in [key(KeyCode::Enter), alt(KeyCode::Enter)] {
                let mut a = app(Kind::Talk);
                a.common.focus = Some("reviewer".into());
                a.key(key(KeyCode::Char('i')));
                a.paste(text);
                assert_eq!(a.key(enter), [choose("reviewer", setting)], "{text:?}");
                assert_eq!(draft(&a, "reviewer"), "");
                // The chooser covers the footer. Typing another letter would no longer probe the empty draft.
                assert!(!pending(&a, "reviewer"));
                assert_eq!(a.common.mode, Mode::Choosing);
                assert_eq!(footer(&a), "CHOOSE  j k · Enter picks · Esc closes");
                // The popup has the keys: one that reaches the pane before it opens does nothing here.
                for code in [
                    KeyCode::Char('i'),
                    KeyCode::Char(':'),
                    KeyCode::Char(' '),
                    KeyCode::Enter,
                    KeyCode::Esc,
                ] {
                    assert!(a.key(key(code)).is_empty());
                    assert_eq!(a.common.mode, Mode::Choosing, "{code:?}");
                }
                assert_eq!(draft(&a, "reviewer"), "");
                a.update(chosen(Ok(None)));
                type_text(&mut a, "ihello");
                assert_eq!(enter_sends(&mut a).body, "hello", "no send was held open");
            }
        }
    }

    #[test]
    fn other_slash_drafts_an_edit_and_a_dictation_are_as_today() {
        for text in ["/model opus", "/modelx", "/clear", "/model\nsecond line"] {
            let mut a = app(Kind::Talk);
            a.key(key(KeyCode::Char('i')));
            a.paste(text);
            let sent = a.key(key(KeyCode::Enter));
            let [Effect::Send(_, p)] = sent.as_slice() else {
                panic!("{text:?} was not sent: {sent:?}")
            };
            assert_eq!(p.body, text);
            assert_eq!(a.common.mode, Mode::Insert);
        }
        // The box holds an edit of a message: its text replaces that message, whatever it says.
        let mut a = with_untaken();
        pick_message(&mut a, "m2");
        a.key(key(KeyCode::Char('e')));
        a.key(ctrl('u'));
        a.paste("/model");
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = sent.as_slice() else {
            panic!("the edit was not sent: {sent:?}")
        };
        assert_eq!(
            (p.edits.as_deref(), p.body.as_str()),
            (Some("m2"), "/model")
        );
        // Acknowledgement ends the flight; it cannot prove the edit was released while still sending.
        assert_eq!(editing(&a), None);
        // Once acknowledged, another /model opens its picker; a stale edit would send it again.
        a.update(Update::Sent("chief".into(), Ok("m5 sent".into())));
        a.paste("/model");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Model)]
        );
        // Enter ends a recording, whatever the draft under it holds.
        let mut a = app(Kind::Talk);
        leave_draft(&mut a, "chief", "/model");
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        assert_eq!(a.key(key(KeyCode::Enter)), [Effect::KeepDictation(1)]);
        assert_eq!(draft(&a, "chief"), "/model");
        assert!(a.dictating());
    }

    #[test]
    fn the_pickers_result_is_said_in_normal_mode() {
        let open = || {
            let mut a = app(Kind::Talk);
            a.key(key(KeyCode::Char('i')));
            a.paste("/model");
            assert_eq!(
                a.key(key(KeyCode::Enter)),
                [choose("chief", Setting::Model)]
            );
            a
        };
        let mut a = open();
        assert!(a.update(chosen(Ok(Some(APPLIED)))).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        let (line, _) = a.footer(100);
        assert_eq!(text(&line).trim_end(), format!("NORMAL  {APPLIED}"));
        assert_eq!(line.spans[1].style, GREEN);
        // It goes at the next key, as any notice does, and i writes again in an empty box.
        a.key(key(KeyCode::Char('i')));
        assert_eq!(a.common.said, None, "first key clears the picker notice");
        a.key(key(KeyCode::Char('x')));
        assert_eq!(
            (a.common.mode.clone(), draft(&a, "chief")),
            (Mode::Insert, "x".into())
        );
        a.key(key(KeyCode::Esc));
        assert!(!footer(&a).contains(APPLIED));

        let mut a = open();
        let why = "invalid seat config: claude has no model 'claude-spark-5-1'";
        a.update(chosen(Err(why)));
        let (line, _) = a.footer(100);
        assert_eq!(text(&line).trim_end(), format!("NORMAL  {why}"));
        assert_eq!(line.spans[1].style, RED);

        // Closed with no change: normal mode, and nothing to say.
        let mut a = open();
        a.update(chosen(Ok(None)));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(footer(&a), "NORMAL  j k pick a message · ? keys");
    }

    #[test]
    fn the_picker_keeps_the_picked_message_and_the_other_drafts() {
        let mut a = with_untaken();
        leave_draft(&mut a, "reviewer", "for the reviewer");
        receive(&mut a, [message("m3", "chief", "@me", "on it")]);
        pick_message(&mut a, "m3");
        a.key(key(KeyCode::Char('r')));
        a.paste("/effort");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Effort)]
        );
        let kept = |a: &App| {
            assert_eq!(picked(a), "m3".parse().ok());
            assert_eq!(editing(a), None);
            assert_eq!(draft(a, "chief"), "");
            assert_eq!(draft(a, "reviewer"), "for the reviewer");
        };
        kept(&a);
        a.update(chosen(Ok(Some("saved for next start: chief effort low"))));
        kept(&a);
        assert_eq!(a.common.mode, Mode::Normal);
        // The message is still the one a reply answers.
        a.key(key(KeyCode::Char('r')));
        a.paste("thanks");
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = sent.as_slice() else {
            panic!("no reply: {sent:?}")
        };
        assert_eq!(p.reply_to.as_deref(), Some("m3"));
    }

    #[test]
    fn another_agent_shown_while_the_picker_is_open_keeps_its_own_draft_and_mode() {
        let mut a = app(Kind::Talk);
        leave_draft(&mut a, "reviewer", "for the reviewer");
        a.key(key(KeyCode::Char('i')));
        a.paste("/model");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Model)]
        );
        a.common.focus = Some("reviewer".into());
        a.switched();
        assert_eq!(a.common.mode, Mode::Choosing);
        // The result is its seat's: the words say so, and nothing of the agent now shown changes.
        assert!(a.update(chosen(Ok(Some(APPLIED)))).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(footer(&a), format!("NORMAL  {APPLIED}"));
        assert_eq!(draft(&a, "reviewer"), "for the reviewer");
        assert_eq!(draft(&a, "chief"), "");

        // A result that arrives in a mode that is not the picker's leaves that mode alone: a recording goes on.
        let mut a = app(Kind::Talk);
        leave_draft(&mut a, "chief", "spoken so far");
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        a.update(chosen(Ok(Some(APPLIED))));
        assert!(a.dictating());
        a.update(Update::Dictated(1, Ok("and more".into())));
        assert_eq!(draft(&a, "chief"), "spoken so far and more");
    }

    #[test]
    fn a_pick_applied_at_once_is_no_draft_and_leaves_a_send_in_flight_alone() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        a.paste("first");
        let sent = a.key(key(KeyCode::Enter));
        assert!(matches!(sent.as_slice(), [Effect::Send(agent, _)] if agent == "chief"));
        // Still unacknowledged, the draft is written over and its Enter opens the picker.
        a.key(ctrl('u'));
        a.paste("/model");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Model)]
        );
        assert!(pending(&a, "chief"));
        // The pick's command went from the picker itself: the part sends nothing and its own send still waits.
        assert!(a.update(chosen(Ok(Some(APPLIED)))).is_empty());
        assert_eq!(footer(&a), format!("NORMAL  {APPLIED}"));
        assert!(pending(&a, "chief"));
        type_text(&mut a, "isecond");
        assert!(footer(&a).contains("sending draft"));
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        a.update(Update::Sent("chief".into(), Ok("m1 sent to chief".into())));

        assert_eq!(
            draft(&a, "chief"),
            "second",
            "the box is not the first send's to empty"
        );
        assert_eq!(enter_sends(&mut a).body, "second");
    }

    #[test]
    fn outside_tmux_the_command_says_it_needs_tmux_and_sends_nothing() {
        let mut a = App::new(Kind::Talk, Some("chief".into()), false);
        a.test_box(None);
        a.key(key(KeyCode::Char('i')));
        a.paste("/effort");
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(draft(&a, "chief"), "");
        assert_eq!(footer(&a), "NORMAL  /effort needs tmux");
    }

    #[test]
    fn the_writing_keys_help_names_the_two_commands() {
        let rows = help_rows(Kind::Talk);
        assert!(
            rows.iter()
                .any(|row| row.starts_with("/model") && row.contains("/effort")),
            "{rows:?}"
        );
    }

    #[test]
    fn in_the_vim_box_the_command_leaves_nothing_to_undo_or_to_type_over() {
        let Some(mut a) = vim_app() else { return };
        type_text(&mut a, "i/model");
        assert_eq!(box_tag(&a), "INSERT");
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Model)]
        );
        assert_eq!(draft(&a, "chief"), "");
        a.update(chosen(Ok(None)));
        assert_eq!(a.common.mode, Mode::Normal);
        type_text(&mut a, "inext");
        assert_eq!(draft(&a, "chief"), "next");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "uu");
        assert!(
            !draft(&a, "chief").contains("/model"),
            "{:?}",
            draft(&a, "chief")
        );
        // On Vim's own keys Enter sends too: the command is caught there as well.
        type_text(&mut a, "ddi/effort");
        a.key(key(KeyCode::Esc));
        assert!(
            a.vim_idle(),
            "NORMAL, not an operator waiting for its motion"
        );
        assert_eq!(
            a.key(key(KeyCode::Enter)),
            [choose("chief", Setting::Effort)]
        );
        assert_eq!(draft(&a, "chief"), "");
    }

    fn vim_app() -> Option<App> {
        nvim::available().then(|| crate::chat::fixtures::app_with_vim(Kind::Talk))
    }

    fn type_text(a: &mut App, text: &str) {
        for c in text.chars() {
            a.key(key(KeyCode::Char(c)));
        }
    }

    const OLD_NVIM_NOTE: &str =
        "nvim 0.9.5 is too old for Vim keys (0.10 or newer); this is the plain box";

    fn simulate_old_nvim(a: &mut App) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let program = nvim::test_program(dir.path(), "nvim", "echo 'NVIM v0.9.5'");
        a.test_box(Some(program));
        dir
    }

    #[test]
    fn insert_footer_explains_why_the_vim_box_is_plain_once() {
        let mut a = app(Kind::Talk);
        let _dir = simulate_old_nvim(&mut a);
        a.key(key(KeyCode::Char('i')));
        assert_eq!(a.common.mode, Mode::Insert);
        let line = a.footer(100).0;
        assert_eq!(text(&line), format!("INSERT  {OLD_NVIM_NOTE}"));
        assert_eq!(line.spans.last().unwrap().style.fg, RED.fg);
        a.key(key(KeyCode::Char('x')));
        assert_eq!(draft(&a, "chief"), "x");
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Char('i')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(a.common.said, None, "no second fallback notice was queued");
    }

    #[test]
    fn a_missing_nvim_leaves_the_original_composer_and_keys() {
        let mut a = app(Kind::Talk);
        let dir = tempfile::tempdir().unwrap();
        a.test_box(Some(dir.path().join("missing")));
        a.update(Update::Message(
            "chief".into(),
            message("m1", "chief", "@me", "first"),
        ));
        on_screen(&mut a, 25);
        type_text(&mut a, "j");
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), "m1".parse().ok());

        a.key(key(KeyCode::Char('i')));
        assert_eq!(a.common.said, None, "silent fallback on first entry");
        type_text(&mut a, "hello 0dd");
        a.key(key(KeyCode::Backspace));
        let (rows, cursor) = input(&mut a, 20, 3);
        assert_eq!(text(&rows[1]), "│ hello 0d         │");
        assert_eq!(cursor, Some(Position::new(10, 1)));
        assert_eq!(a.cursor_bar(), None);
        assert!(text(&a.footer(200).0).ends_with("new line · Esc"));
        assert!(
            footer(&a).starts_with("INSERT  Enter send"),
            "fallback should be silent"
        );
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(input(&mut a, 20, 3).1, None);

        type_text(&mut a, "i");
        a.paste(" pasted");
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = sent.as_slice() else {
            panic!("expected one message")
        };
        assert_eq!(p.body, "hello 0d pasted");
    }

    #[test]
    fn vim_emoji_uses_the_live_byte_cursor_and_undo_restores_the_name() {
        let Some(mut a) = vim_app() else { return };
        a.key(key(KeyCode::Char('i')));
        a.paste("é\nhello :musc tail");
        assert!(!offered(&mut a));
        for _ in " tail".chars() {
            a.key(key(KeyCode::Left));
        }
        assert!(offered(&mut a));
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), "é\nhello 💪 tail");
        assert_eq!(input(&mut a, 60, 4).1, Some(Position::new(12, 2)));
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Char('u')));
        assert_eq!(draft(&a, "chief"), "é\nhello :musc tail");
        assert!(!offered(&mut a));
    }

    #[test]
    fn taking_an_emoji_in_vim_replace_mode_preserves_the_suffix() {
        let Some(mut a) = vim_app() else { return };
        a.key(key(KeyCode::Char('i')));
        a.paste(":musc suffix");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "0lllllR");
        assert!(offered(&mut a));
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(draft(&a, "chief"), "💪 suffix");
        assert_eq!(box_tag(&a), "REPLACE");
        assert_eq!(input(&mut a, 60, 4).1, Some(Position::new(6, 1)));
    }

    #[test]
    fn vim_normal_and_chat_normal_still_take_colon_commands() {
        for vim in [false, true] {
            let mut a = if vim {
                let Some(a) = vim_app() else { continue };
                a
            } else {
                app(Kind::Talk)
            };
            a.key(key(KeyCode::Char('i')));
            type_text(&mut a, ":musc");
            assert!(offered(&mut a));
            a.key(key(KeyCode::Esc));
            assert!(!offered(&mut a));
            for (command, effect) in [("q", Effect::Quit), ("qa", Effect::QuitChat)] {
                type_text(&mut a, &format!(":{command}"));
                assert_eq!(a.common.mode, Mode::Command(command.into()));
                assert!(!offered(&mut a));
                assert_eq!(a.key(key(KeyCode::Enter)), [effect]);
            }
        }
    }

    #[test]
    fn vim_boundary_keeps_replies_and_returns_the_keys_to_chat() {
        let Some(mut a) = vim_app() else { return };
        for (id, body) in [("m1", "first"), ("m2", "second")] {
            a.update(Update::Message(
                "chief".into(),
                message(id, "chief", "@me", body),
            ));
        }
        // App has no box cursor in chat NORMAL, even if Vim was accidentally started already.
        assert!(
            !editor_started(&a),
            "Vim must not start before the first entry"
        );
        on_screen(&mut a, 25);
        type_text(&mut a, "krhelo world");
        assert_eq!(box_tag(&a), "INSERT");
        assert_eq!(a.cursor_bar(), Some(true));
        a.key(key(KeyCode::Esc));
        assert_eq!(box_tag(&a), "NORMAL");
        assert_eq!(a.cursor_bar(), Some(false));
        assert!(text(&a.footer(200).0).starts_with("NORMAL"));
        assert!(text(&a.footer(200).0).contains("Enter replies to m2"));
        type_text(&mut a, "0foslo");
        a.key(key(KeyCode::Esc));
        assert_eq!(draft(&a, "chief"), "hello world");
        type_text(&mut a, "k");
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), "m2".parse().ok());
        type_text(&mut a, "k");
        assert_eq!(picked(&a), "m1".parse().ok());
        type_text(&mut a, "jj");
        assert_eq!(box_tag(&a), "NORMAL");
        assert_eq!(picked(&a), None);
        type_text(&mut a, "d");
        a.key(key(KeyCode::Esc));
        assert_eq!(box_tag(&a), "NORMAL");
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        type_text(&mut a, "j:");
        assert_eq!(a.common.mode, Mode::Command(String::new()));
    }

    #[test]
    fn a_full_vim_row_leaves_its_writing_cursor_on_the_next_empty_row() {
        let Some(mut a) = vim_app() else { return };
        a.key(key(KeyCode::Char('i')));
        a.paste("0123456789abcdef"); // A 20-column box has 16 text cells between its edges.
        let (rows, cursor) = input(&mut a, 20, 3);
        assert_eq!(text(&rows[1]), "│ 0123456789abcdef │");
        assert_eq!(cursor, Some(Position::new(2, 2)));
        assert_eq!(text(&rows[2]), "│                  │");
    }

    #[test]
    fn vim_cursor_and_selection_follow_wrapped_rows_and_focus() {
        let Some(mut a) = vim_app() else { return };
        type_text(&mut a, "ione two three four five six seven");
        let (rows, cursor) = input(&mut a, 20, 8);
        assert_eq!(
            rows[1..4].iter().map(text).collect::<Vec<_>>(),
            [
                "│ one two three    │",
                "│ four five six    │",
                "│ seven            │"
            ]
        );
        assert_eq!(cursor, Some(Position::new(7, 3)));
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "0");
        let (_, cursor) = input(&mut a, 20, 2);
        assert_eq!(cursor, Some(Position::new(2, 1)));
        type_text(&mut a, "$vb");
        let (rows, cursor) = input(&mut a, 20, 2);
        let selected = rows[2]
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert_eq!(selected, "seven");
        assert_eq!(cursor, Some(Position::new(2, 2)));
        assert!(text(&a.footer(60).0).starts_with("VISUAL"));
        a.common.terminal_focused = false;
        assert_eq!(a.cursor_bar(), None);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 20)).unwrap();
        term.draw(|f| crate::chat::app::draw(&mut a, f)).unwrap();
        term.backend_mut().assert_cursor_position(Position::ORIGIN);
    }

    #[test]
    fn vim_multiline_send_and_agent_switch_do_not_reuse_undo_history() {
        let Some(mut a) = vim_app() else { return };
        leave_draft(&mut a, "reviewer", "next");
        type_text(&mut a, "ione two\\");
        assert!(a
            .key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL))
            .is_empty());
        assert_eq!(draft(&a, "chief"), "one two\\");
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        type_text(&mut a, "three");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "gg0wi\\");
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        a.paste("2\n");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "v");
        assert_eq!(box_tag(&a), "VISUAL");
        let sent = a.key(alt(KeyCode::Enter));
        let [Effect::Send(agent, p)] = sent.as_slice() else {
            panic!("expected one held message")
        };
        assert_eq!(p.body, "one \n2\ntwo\nthree");
        assert!(!p.blocker);
        a.update(Update::Sent(agent.clone(), Ok("m1 sent to chief".into())));
        assert_eq!(box_tag(&a), "NORMAL");

        type_text(&mut a, "inext");
        a.key(key(KeyCode::Esc));

        a.common.focus = Some("reviewer".into());
        a.switched();
        type_text(&mut a, "u");
        assert_eq!(
            draft(&a, "reviewer"),
            "next",
            "identical text must not share undo"
        );
        assert_eq!(draft(&a, "chief"), "next");
    }

    #[test]
    fn page_up_while_replying_does_not_snap_back_to_the_selected_message() {
        let Some(mut a) = vim_app() else { return };
        for n in 1..=20 {
            a.update(Update::Message(
                "chief".into(),
                message(&format!("m{n}"), "chief", "@me", "message"),
            ));
        }
        on_screen(&mut a, 20);
        type_text(&mut a, "kr");
        on_screen(&mut a, 20);
        let initial = scroll_before_draw(&a);
        a.key(key(KeyCode::PageUp));
        on_screen(&mut a, 20);
        assert!(scroll_before_draw(&a) > initial);
        assert_eq!(picked(&a), "m20".parse().ok());
        assert_eq!(box_tag(&a), "INSERT");
    }

    #[test]
    fn enter_answers_the_oldest_open_blocker() {
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| {
            s.blocked = vec!["m31".into(), "m40".into()];
        });
        type_text(&mut a, "iyes");
        let p = enter_sends(&mut a);
        assert_eq!(
            (p.to, p.reply_to.as_deref(), p.blocker),
            (None, Some("m31"), false)
        );
        a.update(Update::Sent("chief".into(), Ok("m41 sent".into())));
        a.paste("unrelated");
        let [Effect::Send(_, p)]: [Effect; 1] = a.key(alt(KeyCode::Enter)).try_into().unwrap()
        else {
            panic!("no held send")
        };
        assert_eq!((p.to.as_deref(), p.reply_to), (Some("chief"), None));
    }

    #[test]
    fn selecting_and_replying_uses_the_existing_gaps_and_keeps_the_draft() {
        let mut a = app(Kind::Talk);
        let mut notice = message("m3", "chief", "@me", "chief was interrupted");
        notice.notice = true;
        for m in [
            message("m1", "@me", "chief", "first"),
            message("m2", "chief", "@me", "**second**\nits next line"),
            notice,
            message("m4", "chief", "@me", "fourth"),
        ] {
            a.update(Update::Message("chief".into(), m));
        }
        let rows = |a: &mut App, w| screen(a, w, 30);
        let picked = |a: &App| picked(a).map(|id| id.to_string());
        let press = |a: &mut App, ch| a.key(key(KeyCode::Char(ch)));
        press(&mut a, 'r');
        assert_eq!(a.common.mode, Mode::Normal);
        on_screen(&mut a, 25);
        let unpicked = body_rows(&a, 60).len();
        press(&mut a, 'k');
        assert_eq!(picked(&a).as_deref(), Some("m4"));
        assert!(rows(&mut a, 60)
            .iter()
            .any(|r| r.starts_with(" ╰─") && r.ends_with('╯')));
        press(&mut a, 'k');
        assert_eq!(picked(&a).as_deref(), Some("m2"));
        let body = rows(&mut a, 60);
        let i = body.iter().position(|row| row.contains("m2")).unwrap();
        assert_eq!(
            unpicked,
            body_rows(&a, 60).len(),
            "the outline borrows existing rows"
        );
        assert!(body[i - 1].starts_with(" ╭─") && body[i + 3].ends_with('╯'));
        assert!(body[i..i + 3]
            .iter()
            .all(|r| r.starts_with(" │▎ ") && r.ends_with('│') && width(r) == 59));
        assert!(rows(&mut a, 20).iter().any(|r| r.starts_with("█ chief")));
        press(&mut a, 'j');
        assert_eq!(picked(&a).as_deref(), Some("m4"));
        press(&mut a, 'k');

        chief_status(&mut a, |s| s.blocked = vec!["m4".into()]);
        press(&mut a, 'r');
        assert_eq!(a.common.mode, Mode::Insert);
        let top = text(&input(&mut a, 60, 3).0[0]);
        assert!(top.contains("reply to chief") && top.contains("second") && !top.contains('*'));
        assert!(text(&a.footer(60).0).contains("Enter replies to m2"));
        let status = screen(&mut a, 60, 25)
            .into_iter()
            .find(|r| r.contains("asks you"))
            .unwrap();
        assert!(status.contains("asks you") && !status.contains("Enter answers"));
        press(&mut a, 'x');
        a.key(key(KeyCode::Esc));
        assert_eq!(
            (a.common.mode.clone(), picked(&a).as_deref()),
            (Mode::Normal, Some("m2"))
        );
        press(&mut a, 'r');
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(agent, p)] = sent.as_slice() else {
            panic!("expected a reply")
        };
        assert_eq!(
            (
                p.to.as_deref(),
                p.reply_to.as_deref(),
                p.blocker,
                p.wait,
                p.body.as_str()
            ),
            (None, Some("m2"), true, false, "x")
        );
        a.update(Update::Sent(agent.clone(), Err("not delivered".into())));
        assert_eq!(picked(&a).as_deref(), Some("m2"));
        assert_eq!(draft(&a, "chief"), "x");
        assert_eq!(a.key(key(KeyCode::Enter)), sent);
        a.update(Update::Sent(agent.clone(), Ok("m5 answers m2".into())));
        assert_eq!(picked(&a), None);

        a.key(key(KeyCode::Esc));
        press(&mut a, 'k');
        a.key(key(KeyCode::Esc));
        assert_eq!(picked(&a), None);
        press(&mut a, 'k');
        press(&mut a, 'i');
        assert_eq!((a.common.mode.clone(), picked(&a)), (Mode::Insert, None));
    }

    #[test]
    fn held_replies_keep_the_target_and_open_questions_do_not_propagate_urgency() {
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| s.blocked = vec!["m4".into()]);
        receive(
            &mut a,
            [
                message("m3", "chief", "@me", "earlier"),
                message("m4", "chief", "@me", "question"),
            ],
        );
        pick_message(&mut a, "m3");
        type_text(&mut a, "ron your next turn");
        let [Effect::Send(_, held)]: [Effect; 1] = a.key(alt(KeyCode::Enter)).try_into().unwrap()
        else {
            panic!("no held reply")
        };
        assert_eq!(
            (held.to, held.reply_to.as_deref(), held.blocker, held.wait),
            (None, Some("m3"), false, false)
        );
        a.update(Update::Sent("chief".into(), Ok("m5 sent".into())));
        pick_message(&mut a, "m4");
        type_text(&mut a, "ryes");
        let answer = enter_sends(&mut a);
        assert_eq!(
            (
                answer.to,
                answer.reply_to.as_deref(),
                answer.blocker,
                answer.wait
            ),
            (None, Some("m4"), false, false)
        );
    }

    #[test]
    fn picking_starts_at_the_lowest_visible_message_and_reveals_tall_blocks_from_their_top() {
        let mut a = app(Kind::Talk);
        for (n, body) in [
            (1, "first".into()),
            (2, "tall\n".repeat(30)),
            (3, "last".into()),
        ] {
            a.update(Update::Message(
                "chief".into(),
                message(&format!("m{n}"), "chief", "@me", &body),
            ));
        }
        on_screen(&mut a, 15);
        mouse(&mut a, MouseEventKind::ScrollUp, (5, 5));
        assert_eq!(scroll_before_draw(&a), 3);
        assert_eq!(picked(&a), None);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 15);
        a.key(key(KeyCode::Char('j')));
        assert_eq!(picked(&a), "m2".parse().ok());
        let backend = ratatui::backend::TestBackend::new(60, 15);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| crate::chat::app::draw(&mut a, f)).unwrap();
        assert_eq!(term.backend().buffer()[(1, 1)].symbol(), "╭");
        assert_eq!(term.backend().buffer()[(1, 2)].symbol(), "│");
        a.key(key(KeyCode::Char('G')));
        assert_eq!((scroll_before_draw(&a), picked(&a)), (0, None));
        on_screen(&mut a, 15);
        a.key(key(KeyCode::Char('k')));
        assert_eq!(picked(&a), "m3".parse().ok());
        // A number before the key repeats it: two up from the newest, then one more than there is.
        a.key(key(KeyCode::Char('2')));
        a.key(key(KeyCode::Char('k')));
        assert_eq!(picked(&a), "m1".parse().ok());
        a.key(key(KeyCode::Char('9')));
        a.key(key(KeyCode::Char('j')));
        assert_eq!(picked(&a), "m3".parse().ok());
        a.common.focus = Some("reviewer".into());
        a.switched();
        assert_eq!(picked(&a), None);
    }

    #[test]
    fn the_arrows_pick_messages_as_j_and_k_do() {
        let keys = [
            (KeyCode::Char('j'), KeyCode::Char('k')),
            (KeyCode::Down, KeyCode::Up),
        ];
        for (down, up) in keys {
            let mut a = app(Kind::Talk);
            for id in ["m1", "m2", "m3"] {
                a.update(Update::Message(
                    "chief".into(),
                    message(id, "chief", "@me", "text"),
                ));
            }
            on_screen(&mut a, 15);
            let picks = |a: &mut App, presses: &[KeyCode]| {
                for &code in presses {
                    a.key(key(code));
                }
                (picked(a).map(|id| id.to_string()), scroll_before_draw(a))
            };
            assert_eq!(picks(&mut a, &[up]), (Some("m3".into()), 0), "{up:?}");
            assert_eq!(picks(&mut a, &[up]), (Some("m2".into()), 0), "{up:?}");
            assert_eq!(picks(&mut a, &[down]), (Some("m3".into()), 0), "{down:?}");
            // A number before the key repeats it.
            let two = KeyCode::Char('2');
            assert_eq!(picks(&mut a, &[two, up]), (Some("m1".into()), 0), "{up:?}");
            assert_eq!(
                picks(&mut a, &[two, down]),
                (Some("m3".into()), 0),
                "{down:?}"
            );
            // Rows are scrolled by Ctrl-U and Ctrl-D (and the wheel), which pick nothing else.
            a.key(ctrl('u'));
            assert!(scroll_before_draw(&a) > 0);
            a.key(ctrl('d'));
            assert_eq!(picks(&mut a, &[]), (Some("m3".into()), 0));
        }
    }

    #[test]
    fn down_at_the_newest_message_enters_the_vim_box_as_j_does() {
        for down in [KeyCode::Char('j'), KeyCode::Down] {
            let Some(mut a) = vim_app() else { return };
            for id in ["m1", "m2"] {
                a.update(Update::Message(
                    "chief".into(),
                    message(id, "chief", "@me", "text"),
                ));
            }
            on_screen(&mut a, 15);
            a.key(key(KeyCode::Up));
            a.key(key(KeyCode::Up));
            assert_eq!(picked(&a), "m1".parse().ok(), "{down:?}");
            a.key(key(down));
            assert_eq!(
                (picked(&a), a.common.mode.clone()),
                ("m2".parse().ok(), Mode::Normal),
                "{down:?}"
            );
            a.key(key(down));
            assert_eq!(
                (picked(&a), a.common.mode.clone(), a.vim_mode()),
                (None, Mode::Insert, Some("n")),
                "{down:?}"
            );
        }
    }

    /// Draws the part `rows` high and reads the frame's text under each link it reports, with the link's target.
    fn links_on_screen(a: &mut App, rows: u16) -> Vec<(String, String)> {
        let backend = ratatui::backend::TestBackend::new(60, rows);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::chat::app::draw(a, frame))
            .unwrap();
        let frame = terminal.backend().buffer();
        a.links()
            .iter()
            .map(|link| {
                let text = (link.col..link.col + link.width)
                    .map(|x| frame[(x as u16, link.row as u16)].symbol())
                    .collect();
                (text, link.target.clone())
            })
            .collect()
    }

    /// Draws the part 60 columns wide and `rows` high, as the terminal would.
    fn drawn(a: &mut App, rows: u16) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let backend = ratatui::backend::TestBackend::new(60, rows);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::chat::app::draw(a, frame))
            .unwrap();
        terminal
    }

    /// The first cell of the frame's first row that holds `text`.
    fn find(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, text: &str) -> (u16, u16) {
        let frame = terminal.backend().buffer();
        let wanted: Vec<char> = text.chars().collect();
        for y in 0..frame.area.height {
            let row: Vec<char> = (0..frame.area.width)
                .map(|x| frame[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect();
            if let Some(x) = row.windows(wanted.len()).position(|w| w == wanted) {
                return (x as u16, y);
            }
        }
        panic!("{text:?} is not on screen");
    }

    fn mouse(a: &mut App, kind: MouseEventKind, at: (u16, u16)) -> Vec<Effect> {
        a.mouse(MouseEvent {
            kind,
            column: at.0,
            row: at.1,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Presses at `from`, drags to `to`, draws, and lets go: what the part asks for.
    fn drag(a: &mut App, rows: u16, from: (u16, u16), to: (u16, u16)) -> Vec<Effect> {
        let left = MouseButton::Left;
        assert_eq!(mouse(a, MouseEventKind::Down(left), from), []);
        assert_eq!(mouse(a, MouseEventKind::Drag(left), to), []);
        drawn(a, rows);
        mouse(a, MouseEventKind::Up(left), to)
    }

    #[test]
    fn a_drag_copies_the_text_alone_with_its_wraps_undone() {
        let mut a = app(Kind::Talk);
        let command = "cargo test --workspace --all-targets -- --nocapture --test-threads 1";
        receive(&mut a, [
            message(
                "m1",
                "chief",
                "@me",
                &format!(
                    "Run **this** before you merge anything at all today:\n\n```\n{command}\n```\n\n- first the unit tests of the store and of the daemon\n- then the rest"
                ),
            ),
            message("m2", "@me", "chief", "ok, will do"),
        ]);
        let terminal = drawn(&mut a, 24);
        // From the first word of the message to the end of the second message: everything between, less the
        // bar, the padding and the ids, with each wrapped line whole again and the marks of markdown left out.
        let from = find(&terminal, "Run");
        let to = find(&terminal, "will do");
        let copied = drag(&mut a, 24, from, (to.0 + 6, to.1));
        let sender = "@me  ";
        let Some(Effect::Copy(text)) = copied.first() else {
            panic!("no copy: {copied:?}");
        };
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some("Run this before you merge anything at all today:")
        );
        assert_eq!(lines.next(), Some(""));
        assert_eq!(lines.next(), Some(command));
        assert_eq!(lines.next(), Some(""));
        assert_eq!(
            lines.next(),
            Some("- first the unit tests of the store and of the daemon")
        );
        assert_eq!(lines.next(), Some("- then the rest"));
        assert_eq!(lines.next(), Some(""));
        assert!(lines.next().is_some_and(|head| head.starts_with(sender)));
        assert_eq!(lines.next(), Some("ok, will do"));
        assert_eq!(lines.next(), None);

        // The selection is lit until the next key, on the text's cells only: not on the bar beside them.
        let terminal = drawn(&mut a, 24);
        let lit = |x: u16, y: u16| {
            terminal.backend().buffer()[(x, y)]
                .modifier
                .contains(Modifier::REVERSED)
        };
        assert!(lit(from.0, from.1) && !lit(from.0 - 2, from.1));
        a.key(key(KeyCode::Char('j')));
        let terminal = drawn(&mut a, 24);
        assert!(!terminal.backend().buffer()[(from.0, from.1)]
            .modifier
            .contains(Modifier::REVERSED));

        // Part of one row; a click alone copies nothing; nor does a drag over the ids.
        let at = find(&terminal, "will do");
        let part = drag(&mut a, 24, at, (at.0 + 3, at.1));
        assert_eq!(part, [Effect::Copy("will".into())]);
        let left = MouseButton::Left;
        mouse(&mut a, MouseEventKind::Down(left), at);
        assert_eq!(mouse(&mut a, MouseEventKind::Up(left), at), []);
        let id = find(&terminal, "m2");
        assert_eq!(drag(&mut a, 24, id, (id.0 + 1, id.1)), []);
    }

    fn click(a: &mut App, at: (u16, u16)) {
        assert_eq!(mouse(a, MouseEventKind::Down(MouseButton::Left), at), []);
        assert_eq!(mouse(a, MouseEventKind::Up(MouseButton::Left), at), []);
    }

    #[test]
    fn a_click_in_the_draft_starts_writing_and_a_message_click_leaves_its_text_kept() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "first message"),
                message("m2", "chief", "@me", "latest one"),
            ],
        );
        let term = drawn(&mut a, 20);
        let msg = find(&term, "latest one");
        assert_eq!(
            mouse(&mut a, MouseEventKind::Down(MouseButton::Left), msg),
            []
        );
        assert_eq!(picked(&a), None, "pick only on release");
        assert_eq!(
            mouse(&mut a, MouseEventKind::Up(MouseButton::Left), msg),
            []
        );
        assert_eq!(picked(&a), Some("m2".parse().unwrap()));
        let at = find(&drawn(&mut a, 20), "i to write to chief");
        click(&mut a, at);
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(picked(&a), None, "a box click is i, not reply");
        a.paste("kept draft");
        let term = drawn(&mut a, 20);
        click(&mut a, find(&term, "kept draft"));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(draft(&a, "chief"), "kept draft");
        a.update(Update::Said(Ok("old footer notice".into())));
        click(&mut a, find(&term, "first message"));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), Some("m1".parse().unwrap()));
        assert_eq!(draft(&a, "chief"), "kept draft");
        assert!(!footer(&a).contains("old footer notice"));
        assert_eq!(
            a.key(key(KeyCode::Char('y'))),
            [Effect::Copy("first message".into())]
        );
        a.key(key(KeyCode::Char('r')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(picked(&a), Some("m1".parse().unwrap()));
        assert!(text(&input(&mut a, 60, 4).0[0]).contains("reply to chief"));
        // The title can keep saying “first message” after its block has gone off screen.
        // Fill the view, then grow the reply box: the original message header must stay visible.
        receive(
            &mut a,
            (3..=20).map(|n| message(&format!("m{n}"), "chief", "@me", "later")),
        );
        a.paste("\nline two\nline three\nline four");
        let frame = drawn(&mut a, 20);
        find(&frame, "line four");
        assert!(
            lines(&frame).iter().map(text).any(|r| r
                .trim_end_matches(|c: char| c.is_whitespace() || c == '│')
                .ends_with("m1")),
            "the reply target's header must still be visible"
        );
    }

    #[test]
    fn clicking_the_visible_tail_of_a_tall_message_reveals_its_top() {
        let mut a = app(Kind::Talk);
        let body = (0..35)
            .map(|i| format!("long line {i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", &body),
                message("m2", "chief", "@me", "latest one"),
            ],
        );
        let tail = find(&drawn(&mut a, 14), "long line 34");
        click(&mut a, tail);
        assert_eq!(picked(&a), Some("m1".parse().unwrap()));
        assert!(scroll_before_draw(&a) == 0);
        let term = drawn(&mut a, 14);
        find(&term, "long line 00");
        assert!(scroll_before_draw(&a) > 0);
    }

    #[test]
    fn clicks_on_the_picked_outline_include_its_top_and_its_bottom_in_the_reserved_gap() {
        for edge in ['╭', '╰'] {
            let mut a = app(Kind::Talk);
            receive(&mut a, [message("m1", "chief", "@me", "latest")]);
            drawn(&mut a, 20);
            pick_message(&mut a, "m1");
            a.key(key(KeyCode::Char('r')));
            let term = drawn(&mut a, 20);
            // The picked message's outline comes before the composer (which uses the same corner glyphs).
            let at = find(&term, &edge.to_string());
            click(&mut a, at);
            assert_eq!(a.common.mode, Mode::Normal, "corner {edge}");
            assert_eq!(picked(&a), Some("m1".parse().unwrap()));
        }
    }

    #[test]
    fn non_message_clicks_clear_the_drag_highlight_but_not_the_pick() {
        let mut a = app(Kind::Talk);
        let mut notice = message("m2", "chief", "@me", "a timestamped notice");
        notice.notice = true;
        receive(&mut a, [message("m1", "chief", "@me", "pick this"), notice]);
        let term = drawn(&mut a, 22);
        let line = find(&term, "pick this");
        click(&mut a, line);
        let term = drawn(&mut a, 22);
        let line = find(&term, "pick this");
        let ns = find(&term, "a timestamped notice");
        let day = (
            2,
            find(
                &term,
                &local_time(0)
                    .unwrap()
                    .date()
                    .strftime("%a %-d %b")
                    .to_string(),
            )
            .1,
        );
        let footer = find(&term, "NORMAL");
        for at in [(2, 0), (2, 1), day, ns, footer] {
            assert_eq!(
                drag(&mut a, 22, line, (line.0 + 3, line.1)),
                [Effect::Copy("pick".into())]
            );
            let lit = |term: &ratatui::Terminal<ratatui::backend::TestBackend>| {
                term.backend().buffer()[line]
                    .modifier
                    .contains(Modifier::REVERSED)
            };
            assert!(lit(&drawn(&mut a, 22)));
            click(&mut a, at);
            assert!(!lit(&drawn(&mut a, 22)));
            assert_eq!(picked(&a), Some("m1".parse().unwrap()));
            assert_eq!(a.common.mode, Mode::Normal);
        }
    }

    #[test]
    fn talk_clicks_require_a_plain_press_and_release_without_a_drag_in_a_clickable_mode() {
        let mut a = app(Kind::Talk);
        receive(&mut a, [message("m1", "chief", "@me", "the target")]);
        let term = drawn(&mut a, 20);
        let at = find(&term, "the target");
        let box_at = find(&term, "i to write to chief");
        let left = MouseButton::Left;
        assert_eq!(mouse(&mut a, MouseEventKind::Up(left), at), []);
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
        ] {
            for kind in [MouseEventKind::Down(left), MouseEventKind::Up(left)] {
                assert_eq!(
                    a.mouse(MouseEvent {
                        kind,
                        column: at.0,
                        row: at.1,
                        modifiers
                    }),
                    []
                );
            }
            assert_eq!(picked(&a), None);
        }
        mouse(&mut a, MouseEventKind::Down(left), at);
        mouse(&mut a, MouseEventKind::Drag(left), at);
        assert_eq!(mouse(&mut a, MouseEventKind::Up(left), at), []);
        assert_eq!(picked(&a), None);
        mouse(&mut a, MouseEventKind::Down(left), at);
        assert_eq!(mouse(&mut a, MouseEventKind::Up(left), box_at), []);
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), None);
        for keys in ["fch", "/ch", ":status", "?", ":output", "w", " "] {
            let mut a = app(Kind::Talk);
            receive(&mut a, [message("m1", "chief", "@me", "the target")]);
            drawn(&mut a, 20);
            type_text(&mut a, keys);
            match keys {
                ":output" => {
                    a.key(key(KeyCode::Enter));
                    a.key(key(KeyCode::Char(':')));
                    assert_eq!(a.common.mode, Mode::Output);
                }
                "w" => a.pick(vec!["logs".into()]),
                " " => {
                    a.key(key(KeyCode::Enter));
                    assert!(a.dictating());
                }
                _ => (),
            }
            let mode = a.common.mode.clone();
            assert_ne!(mode, Mode::Normal);
            drawn(&mut a, 20);
            for coord in [at, box_at] {
                click(&mut a, coord);
                assert_eq!(picked(&a), None);
                assert_eq!(a.common.mode, mode);
            }
        }
    }

    #[test]
    fn an_untaken_message_can_be_edited_after_a_click_but_the_edit_stays_tied_to_it() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "earlier message"),
                message("m2", "@me", "chief", "my own message"),
            ],
        );
        set_untaken(&mut a, &["m2"]);
        let term = drawn(&mut a, 20);
        click(&mut a, find(&term, "my own message"));
        a.key(key(KeyCode::Char('e')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(editing(&a), Some("m2".parse().unwrap()));
        let term = drawn(&mut a, 20);
        click(&mut a, find(&term, "earlier message"));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), Some("m2".parse().unwrap()));
        assert_eq!(editing(&a), Some("m2".parse().unwrap()));
        assert_eq!(draft(&a, "chief"), "my own message");
    }

    #[test]
    fn y_copies_the_picked_message_as_written_and_the_wheel_scrolls() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message(
                    "m1",
                    "chief",
                    "@me",
                    "Run **this**:\n\n```\ncargo test\n```",
                ),
                message("m2", "@me", "chief", "ok"),
            ],
        );
        drawn(&mut a, 24);
        assert_eq!(a.key(key(KeyCode::Char('y'))), []);
        assert_eq!(fault(&a), "j k pick a message, then y copies it");
        pick_message(&mut a, "m1");
        assert_eq!(
            a.key(key(KeyCode::Char('y'))),
            [Effect::Copy("Run **this**:\n\n```\ncargo test\n```".into())]
        );
        mouse(&mut a, MouseEventKind::ScrollUp, (5, 5));
        assert_eq!(scroll_before_draw(&a), 3);
        mouse(&mut a, MouseEventKind::ScrollDown, (5, 5));
        assert_eq!(scroll_before_draw(&a), 0);
        // A turn of the wheel counts as the next key: a `d` that waited for its second key waits no longer.
        assert_eq!(a.key(key(KeyCode::Char('d'))), []);
        let waiting = footer(&a);
        assert_eq!(waiting, "NORMAL  d");
        mouse(&mut a, MouseEventKind::ScrollUp, (5, 5));
        assert_ne!(footer(&a), waiting);
        assert_eq!(a.key(key(KeyCode::Char('d'))), []);
        assert_eq!(footer(&a), waiting);
        // The other parts leave the mouse to tmux.
        let mut list = app(Kind::Agents);
        assert_eq!(mouse(&mut list, MouseEventKind::ScrollUp, (5, 5)), []);
    }

    #[test]
    fn y_copies_the_tex_that_was_written_not_the_drawing() {
        let mut a = app(Kind::Talk);
        let source = r"Let \(f(x)=x^2\).";
        receive(&mut a, [message("m1", "chief", "@me", source)]);
        let term = drawn(&mut a, 24);
        find(&term, "Let f(x) = x².");
        pick_message(&mut a, "m1");
        assert_eq!(
            a.key(key(KeyCode::Char('y'))),
            [Effect::Copy(source.into())]
        );
    }

    #[test]
    fn a_drag_copies_display_matrix_rows_in_reading_order() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [message(
                "m1",
                "chief",
                "@me",
                r"\[v=\begin{bmatrix}x^2&1\\0&y^2\end{bmatrix}\]",
            )],
        );
        let term = drawn(&mut a, 24);
        let from = find(&term, "v = ┌");
        let to = find(&term, "y² ┘");
        assert_eq!(
            drag(&mut a, 24, from, (to.0 + 3, to.1)),
            [Effect::Copy("v = ┌ x²   1 ┐\n    └  0  y² ┘".into())]
        );
    }

    #[test]
    fn links_are_reported_where_the_frame_shows_them() {
        let mut a = app(Kind::Talk);
        let address = "https://example.com/a-long-path/that-the-chat-has-to-wrap/numbers.html";
        receive(
            &mut a,
            [
                message(
                    "m1",
                    "chief",
                    "@me",
                    "The plan is in [the pull request](https://example.com/pull/12).",
                ),
                message("m2", "@me", "chief", &format!("> see {address} for more")),
            ],
        );
        // The conversation is shorter than the pane and sits at its bottom.
        let links = links_on_screen(&mut a, 30);
        assert_eq!(
            links[0],
            (
                "the pull request".into(),
                "https://example.com/pull/12".into()
            )
        );
        let wrapped: String = links[1..].iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(wrapped, address);
        assert_eq!(links.len(), 3);
        assert!(links[1..].iter().all(|(_, target)| target == address));
        // The box round a picked message moves nothing.
        a.key(key(KeyCode::Char('k')));
        assert!(picked(&a).is_some());
        assert_eq!(links_on_screen(&mut a, 30), links);
        a.key(key(KeyCode::Esc));
        // A pane too short for all of it reports what it shows.
        let fewer = links_on_screen(&mut a, 11);
        assert!(!fewer.is_empty() && fewer.len() < links.len());
        assert!(fewer.iter().all(|link| links.contains(link)));
        // Nothing under an overlay is a link.
        a.key(key(KeyCode::Char('?')));
        assert_eq!(links_on_screen(&mut a, 30), []);
    }

    /// Draws the part once, `rows` high, as the terminal would.
    fn on_screen(a: &mut App, rows: u16) {
        let backend = ratatui::backend::TestBackend::new(60, rows);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| super::super::app::draw(a, frame))
            .unwrap();
    }

    #[test]
    fn seen_after_two_seconds_shown_and_not_while_hidden() {
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| {
            s.unseen = 1;
        });
        a.update(Update::Message(
            "chief".into(),
            message("m5", "chief", "@me", "hi"),
        ));
        on_screen(&mut a, 20);
        assert!(a.tick(1_000).is_empty());
        assert!(a.tick(2_999).is_empty());
        assert_eq!(a.tick(3_000), [Effect::Seen("chief".into(), "m5".into())]);
        assert!(a.tick(9_000).is_empty(), "sent once");

        let mut hidden = app(Kind::Talk);
        hidden.common.shown = false;
        chief_status(&mut hidden, |s| {
            s.unseen = 1;
        });
        hidden.update(Update::Message(
            "chief".into(),
            message("m5", "chief", "@me", "hi"),
        ));
        on_screen(&mut hidden, 20);
        hidden.tick(0);
        assert!(hidden.tick(10_000).is_empty());

        // The agents part never marks anything.
        let mut list = app(Kind::Agents);
        list.update(Update::Message(
            "chief".into(),
            message("m5", "chief", "@me", "hi"),
        ));
        list.tick(0);
        assert!(list.tick(10_000).is_empty());
    }

    #[test]
    fn seen_at_the_end_and_again_after_a_failure() {
        let unseen = |a: &mut App, n| {
            chief_status(a, |s| {
                s.unseen = n;
            });
        };
        // Help over the conversation: nothing is shown, so nothing is seen; closed, the two seconds start.
        let mut a = app(Kind::Talk);
        unseen(&mut a, 1);
        a.update(Update::Message(
            "chief".into(),
            message("m5", "chief", "@me", "hi"),
        ));
        a.key(key(KeyCode::Char('?')));
        on_screen(&mut a, 20);
        a.tick(0);
        assert!(a.tick(5_000).is_empty(), "covered by help");
        a.key(key(KeyCode::Esc));
        on_screen(&mut a, 20);
        assert!(a.tick(6_000).is_empty());
        assert_eq!(a.tick(8_000), [Effect::Seen("chief".into(), "m5".into())]);
        // atmd did not take it: asked again once shown two seconds more.
        a.update(Update::NotSeen(
            "chief".into(),
            "m5".into(),
            "atmd is not running".into(),
        ));
        assert_eq!(fault(&a), "atmd is not running");
        assert!(a.tick(8_100).is_empty());
        assert_eq!(a.tick(10_100), [Effect::Seen("chief".into(), "m5".into())]);

        // Three unseen, two of them loaded: seeing the conversation's end is enough.
        let mut a = app(Kind::Talk);
        unseen(&mut a, 3);
        for (id, from) in [("m7", "chief"), ("m8", "@me"), ("m9", "chief")] {
            let to = if from == "chief" { "@me" } else { "chief" };
            a.update(Update::Message("chief".into(), message(id, from, to, "x")));
        }
        on_screen(&mut a, 20);
        a.tick(0);
        assert!(a.tick(1_999).is_empty());
        assert_eq!(a.tick(2_000), [Effect::Seen("chief".into(), "m9".into())]);
    }

    #[test]
    fn seat_overlays_and_popups_do_not_mark_messages_seen_while_covered() {
        use super::super::seat_create::Proposal;

        // These four covered states can be opened from Talk. Usage is an Agents sheet.
        let cover = |a: &mut App, mode: &str| {
            if mode == "picker" {
                type_text(a, "i/model");
                a.key(key(KeyCode::Enter));
                assert_eq!(a.common.mode, Mode::Choosing);
            } else {
                let [Effect::NamePopup(id, _)]: [Effect; 1] =
                    a.key(key(KeyCode::Char('o'))).try_into().unwrap()
                else {
                    panic!("expected name popup")
                };
                if mode == "name" {
                    return;
                }
                a.update(Update::SeatNamed(id, Ok(Some("helper".parse().unwrap()))));
                let Mode::LoadSeat(request) = a.common.mode else {
                    panic!("expected seat defaults")
                };
                a.update(Update::SeatDefaults(
                    request,
                    Ok(Box::new(Proposal {
                        name: "helper".parse().unwrap(),
                        config: Default::default(),
                        responsibilities: String::new(),
                        section_title: None,
                        start_dir: "/work".into(),
                    })),
                ));
                assert!(matches!(a.common.mode, Mode::ConfirmSeat(_)));
                if mode == "create" {
                    a.key(key(KeyCode::Enter));
                    assert_eq!(a.common.mode, Mode::CreatingSeat(None));
                }
            }
        };
        for mode in ["confirm", "name", "create", "picker"] {
            let mut a = app(Kind::Talk);
            chief_status(&mut a, |s| {
                s.unseen = 1;
            });
            a.update(Update::Message(
                "chief".into(),
                message("m5", "chief", "@me", "hi"),
            ));
            // Draw once so end_drawn and drawn hold m5 before the overlay/popup opens.
            on_screen(&mut a, 20);
            assert!(a.tick(0).is_empty());
            cover(&mut a, mode);
            on_screen(&mut a, 20);
            assert!(a.tick(5_000).is_empty(), "covered by {mode:?}");
            // Leaving the overlay/popup restarts the two-second timer once visible again.
            match mode {
                "create" => {
                    a.update(Update::SeatCreated(Ok(None)));
                }
                "picker" => {
                    a.update(chosen(Ok(None)));
                }
                _ => {
                    a.key(key(KeyCode::Esc));
                }
            }
            assert_eq!(a.common.mode, Mode::Normal);
            on_screen(&mut a, 20);
            assert!(a.tick(6_000).is_empty(), "{mode:?}");
            assert!(a.tick(7_999).is_empty(), "{mode:?}");
            assert_eq!(
                a.tick(8_000),
                [Effect::Seen("chief".into(), "m5".into())],
                "{mode:?}"
            );

            // A reply arriving while covered also starts the unread line and waits to be seen.
            let mut b = app(Kind::Talk);
            b.update(Update::Message(
                "chief".into(),
                message("m1", "chief", "@me", "earlier"),
            ));
            on_screen(&mut b, 20);
            assert!(b.tick(0).is_empty());
            cover(&mut b, mode);
            on_screen(&mut b, 20);
            chief_status(&mut b, |s| {
                s.unseen = 1;
            });
            b.update(Update::Message(
                "chief".into(),
                message("m2", "chief", "@me", "reply while covered"),
            ));
            assert!(b.tick(1_000).is_empty(), "{mode:?}");
            assert_eq!(below_new_line(&b), Some("m2".into()), "{mode:?}");
            assert!(b.tick(4_000).is_empty(), "{mode:?}");
        }

        // The footer-only name prompt leaves the conversation visible.
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| {
            s.unseen = 1;
        });
        a.update(Update::Message(
            "chief".into(),
            message("m5", "chief", "@me", "hi"),
        ));
        a.key(key(KeyCode::Char('o')));
        a.update(Update::SeatNamed(1, Err("popup unavailable".into())));
        a.paste("helper");
        assert!(matches!(a.common.mode, Mode::NameSeat { .. }));
        on_screen(&mut a, 20);
        assert!(a.tick(0).is_empty());
        assert_eq!(a.tick(2_000), [Effect::Seen("chief".into(), "m5".into())]);
    }

    #[test]
    fn seeing_the_end_clears_unseen_above_a_newest_that_fills_the_pane() {
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| {
            s.unseen = 2;
        });
        let long = vec!["line"; 40].join("\n");
        for (id, body) in [("m1", "short"), ("m2", long.as_str())] {
            a.update(Update::Message(
                "chief".into(),
                message(id, "chief", "@me", body),
            ));
        }
        // Even while a row of the newest is visible, scrolling up is not seeing the end.
        mouse(&mut a, MouseEventKind::ScrollUp, (5, 3));
        on_screen(&mut a, 12);
        a.tick(0);
        assert!(a.tick(5_000).is_empty());
        a.key(key(KeyCode::Char('G')));
        on_screen(&mut a, 12);
        a.tick(5_100);
        assert!(a.tick(7_099).is_empty());
        assert_eq!(a.tick(7_100), [Effect::Seen("chief".into(), "m2".into())]);
    }

    #[test]
    fn a_different_end_or_connection_loss_restarts_the_seen_clock() {
        let mut a = app(Kind::Talk);
        chief_status(&mut a, |s| s.unseen = 1);
        for id in ["m1", "m2"] {
            a.update(Update::Message(
                "chief".into(),
                message(id, "chief", "@me", "hi"),
            ));
            assert!(a.tick(2_000).is_empty(), "not drawn yet");
            on_screen(&mut a, 20);
            assert!(a.tick(2_000).is_empty());
        }
        a.update(Update::Lost("disconnected".into()));
        assert!(a.tick(4_000).is_empty());
        statuses(&mut a, |_| {});
        assert!(a.tick(4_100).is_empty());
        assert_eq!(a.tick(6_100), [Effect::Seen("chief".into(), "m2".into())]);
    }

    fn unseen(a: &mut App, count: u64) {
        chief_status(a, |s| s.unseen = count);
    }

    fn incoming(a: &mut App, id: &str) {
        a.update(Update::Message(
            "chief".into(),
            message(id, "chief", "@me", "batch report"),
        ));
    }

    #[test]
    fn new_line_waits_for_earlier_history_even_after_the_count_clears() {
        let mut a = app(Kind::Talk);
        unseen(&mut a, 3);
        for id in ["m3", "m4"] {
            incoming(&mut a, id);
        }
        assert!(a.tick(0).is_empty(), "not yet watching the end");
        assert_eq!(below_new_line(&a), None);
        on_screen(&mut a, 20);
        assert!(a.tick(100).is_empty());
        assert_eq!(a.tick(2_100), [Effect::Seen("chief".into(), "m4".into())]);
        unseen(&mut a, 0);
        a.tick(2_200);
        assert_eq!(below_new_line(&a), None);

        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        incoming(&mut a, "m2");
        assert_eq!(below_new_line(&a).as_deref(), Some("m2"));
        incoming(&mut a, "m5");
        assert_eq!(
            below_new_line(&a).as_deref(),
            Some("m2"),
            "m5 is past the saved end"
        );
        a.common.shown = false;
        unseen(&mut a, 1);
        a.tick(2_300);
        assert_eq!(
            below_new_line(&a).as_deref(),
            Some("m5"),
            "a new live mark replaces the saved one"
        );
    }

    #[test]
    fn new_line_follows_the_live_count_even_when_status_beats_history() {
        let mut a = app(Kind::Talk);
        unseen(&mut a, 1);
        incoming(&mut a, "m1");
        a.tick(0);
        assert_eq!(
            below_new_line(&a).as_deref(),
            Some("m1"),
            "only the old message is loaded"
        );
        incoming(&mut a, "m2");
        assert_eq!(below_new_line(&a).as_deref(), Some("m2"));

        unseen(&mut a, 2);
        a.tick(100);
        incoming(&mut a, "m3");
        assert_eq!(
            below_new_line(&a).as_deref(),
            Some("m2"),
            "an additional unread keeps the start"
        );
    }

    #[test]
    fn a_reply_while_watching_the_end_does_not_start_a_new_line() {
        let mut a = app(Kind::Talk);
        incoming(&mut a, "m1");
        on_screen(&mut a, 20);
        assert!(a.tick(0).is_empty());
        unseen(&mut a, 1); // status can arrive in a different frame than the reply
        assert!(a.tick(900).is_empty());
        assert_eq!(below_new_line(&a), None);
        incoming(&mut a, "m2");
        assert!(a.tick(1_000).is_empty());
        assert_eq!(below_new_line(&a), None);
        on_screen(&mut a, 20);
        assert!(a.tick(1_100).is_empty());
        assert!(a.tick(3_099).is_empty());
        assert_eq!(a.tick(3_100), [Effect::Seen("chief".into(), "m2".into())]);
        unseen(&mut a, 0);
        a.tick(3_200);
        assert_eq!(below_new_line(&a), None);
    }

    #[test]
    fn a_reply_while_scrolled_up_hidden_or_covered_starts_a_new_line() {
        for (shown, mode, scroll) in [
            (true, Mode::Normal, 1),
            (false, Mode::Normal, 0),
            (true, Mode::Help, 0),
        ] {
            let mut a = app(Kind::Talk);
            a.update(Update::Message(
                "chief".into(),
                message("m1", "chief", "@me", &"earlier batch\n".repeat(20)),
            ));
            on_screen(&mut a, 20);
            assert!(a.tick(0).is_empty());
            a.common.shown = shown;
            if mode == Mode::Help {
                a.key(key(KeyCode::Char('?')));
            }
            if scroll != 0 {
                mouse(&mut a, MouseEventKind::ScrollUp, (4, 3));
            }
            on_screen(&mut a, 20);
            unseen(&mut a, 1);
            incoming(&mut a, "m2");
            assert!(a.tick(1_000).is_empty());
            assert_eq!(below_new_line(&a).as_deref(), Some("m2"));
            assert!(a.tick(4_000).is_empty());
        }
    }

    #[test]
    fn the_new_line_survives_seen_but_goes_after_a_send_or_switch() {
        let mut a = app(Kind::Talk);
        unseen(&mut a, 1);
        incoming(&mut a, "m1");
        a.tick(0);
        on_screen(&mut a, 20);
        a.tick(100);
        assert_eq!(a.tick(2_100), [Effect::Seen("chief".into(), "m1".into())]);
        unseen(&mut a, 0);
        a.tick(2_200);
        assert_eq!(below_new_line(&a).as_deref(), Some("m1"));

        a.key(key(KeyCode::Char('i')));
        a.paste("thanks");
        assert!(matches!(
            a.key(key(KeyCode::Enter)).as_slice(),
            [Effect::Send(..)]
        ));
        a.update(Update::Sent("chief".into(), Err("not delivered".into())));
        assert_eq!(below_new_line(&a).as_deref(), Some("m1"));
        assert!(matches!(
            a.key(key(KeyCode::Enter)).as_slice(),
            [Effect::Send(..)]
        ));
        // When the send completes out of view, the still-positive count doesn't recreate the mark.
        a.common.shown = false;
        unseen(&mut a, 1);
        incoming(&mut a, "m2");
        a.tick(2_300);
        assert_eq!(below_new_line(&a).as_deref(), Some("m2"));
        a.update(Update::Sent("chief".into(), Ok("m3 sent".into())));
        a.tick(2_400);
        assert_eq!(below_new_line(&a), None);

        unseen(&mut a, 0);
        a.tick(2_500);
        unseen(&mut a, 1);
        incoming(&mut a, "m4");
        a.tick(3_000);
        assert_eq!(below_new_line(&a).as_deref(), Some("m4"));
        a.common.focus = Some("reviewer".into());
        a.switched();
        a.common.focus = Some("chief".into());
        a.switched();
        unseen(&mut a, 0);
        incoming(&mut a, "m4");
        a.tick(4_000);
        assert_eq!(below_new_line(&a), None);
    }

    #[test]
    fn new_line_is_red_after_the_day_rule_and_is_never_picked() {
        let mut a = app(Kind::Talk);
        let mut first_unread = message("m2", "chief", "@me", "first unread");
        first_unread.at = 2 * 86_400_000;
        let mut firing = message("m3", "chief", "chief", "scheduled");
        firing.at = first_unread.at;
        firing.firing = Some(atm_core::message::Firing {
            schedule: "s1".parse().unwrap(),
            for_: "@me".parse().unwrap(),
            due: first_unread.at,
            attempt: 1,
            check: None,
        });
        let mut latest = message("m4", "@me", "chief", "mine");
        latest.at = first_unread.at;
        unseen(&mut a, 1);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "old"),
                first_unread,
                firing,
                latest,
            ],
        );
        a.tick(0); // Not yet watching; keep the mark after the count clears.
        drawn(&mut a, 35);
        a.tick(1);
        assert_eq!(a.tick(2_001), [Effect::Seen("chief".into(), "m4".into())]);
        unseen(&mut a, 0);
        pick_message(&mut a, "m1");
        let term = drawn(&mut a, 35);
        let (x, y) = find(&term, "─ new ─");
        assert_eq!(term.backend().buffer()[(x, y)].style(), cell_style(RED));
        let rows = lines(&term);
        assert!(
            text(&rows[usize::from(y) - 1]).contains("Jan"),
            "the date rule comes first"
        );
        assert!(text(&rows[usize::from(y) + 2]).trim_end().ends_with("m2"));
        click(&mut a, (3, y));
        assert_eq!(picked(&a), "m1".parse().ok());
        click(&mut a, (3, y + 2));
        assert_eq!(picked(&a), "m2".parse().ok());
    }

    #[test]
    fn scrolled_to_the_top_of_a_full_page_it_asks_for_the_next() {
        let mut a = app(Kind::Talk);
        let number = |n: usize| format!("m{}", n + 1000);
        for n in 0..PAGE {
            a.update(Update::Message(
                "chief".into(),
                message(&number(n), "chief", "@me", "x"),
            ));
        }
        assert!(a.streams().contains(&Stream::History("chief".into(), PAGE)));
        on_screen(&mut a, 12);
        assert_eq!(history_limit(&a), PAGE, "not at the top");
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        // The longer page keeps what is loaded, and the earlier messages go in their places.
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        a.update(Update::Message(
            "chief".into(),
            message("m900", "chief", "@me", "x"),
        ));
        a.update(Update::Message(
            "chief".into(),
            message(&number(0), "chief", "@me", "x"),
        ));
        let ids: Vec<String> = headers(&mut a);
        assert_eq!(ids.len(), PAGE + 1);
        assert_eq!(&ids[..2], ["m900", "m1000"]);
    }

    #[test]
    fn talk_draws_in_30_columns() {
        let mut a = app(Kind::Talk);
        let mut ask = message(
            "m3",
            "chief",
            "@ada",
            "Should the trace pane open by itself when an agent starts working?",
        );
        ask.blocker = true;
        receive(
            &mut a,
            [message("m1", "@ada", "chief", "look at PR 12"), ask],
        );
        chief_status(&mut a, |s| {
            s.blocked = vec!["m3".into()];
            s.work = working(
                crate::chat::text::now_ms().saturating_sub(60_000),
                "waiting on @ada",
            );
        });
        let joined = screen(&mut a, 30, 35);
        for row in body_rows(&a, 30)
            .into_iter()
            .chain([a.title(30), a.footer(30).0])
        {
            assert!(row.width() <= 30, "{row}");
        }
        for row in lower_rows(&mut a, 30) {
            assert!(row.width() <= 30, "{row}");
        }
        assert!(joined.iter().any(|r| r.contains("asks you")), "{joined:?}");
        assert!(
            joined.iter().any(|r| r.contains("◐ working 1m")),
            "{joined:?}"
        );
    }

    fn set_untaken(a: &mut App, ids: &[&str]) {
        chief_status(a, |s| {
            s.untaken = ids.iter().map(|id| id.to_string()).collect();
        });
    }

    /// A talk part on chief with three of his messages and one of chief's; m2 and m4 are not yet taken.
    fn with_untaken() -> App {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "@ada", "chief", "look at PR 12"),
                message("m2", "@ada", "chief", "and PR 13"),
                message("m3", "chief", "@ada", "on it"),
                message("m4", "@ada", "chief", "also the lints"),
            ],
        );
        set_untaken(&mut a, &["m2", "m4"]);
        on_screen(&mut a, 30);
        a
    }

    fn pick_message(a: &mut App, id: &str) {
        let term = drawn(a, 35);
        click(a, find(&term, id));
        assert_eq!(picked(a), id.parse().ok());
    }

    fn footer(a: &App) -> String {
        text(&a.footer(100).0).trim_end().to_owned()
    }

    #[test]
    fn completing_an_emoji_keeps_the_reply_or_edit_target() {
        for (command, id) in [('r', "m3"), ('e', "m2")] {
            let mut a = with_untaken();
            pick_message(&mut a, id);
            a.key(key(KeyCode::Char(command)));
            assert!(!offered(&mut a));
            a.paste(" :musc");
            assert!(offered(&mut a));
            assert!(a.key(key(KeyCode::Enter)).is_empty());
            assert!(!offered(&mut a));
            assert_eq!(picked(&a), id.parse().ok());
            let sent = a.key(key(KeyCode::Enter));
            let [Effect::Send(_, params)] = sent.as_slice() else {
                panic!("expected reply or edit");
            };
            assert!(params.body.ends_with('💪'));
            assert_eq!(
                params.reply_to.as_deref().or(params.edits.as_deref()),
                Some(id)
            );
        }
    }

    #[test]
    fn e_puts_an_untaken_message_of_mine_in_the_box_and_enter_replaces_it() {
        let mut a = with_untaken();
        pick_message(&mut a, "m2");
        assert!(footer(&a).contains("· e edit ·"), "{}", footer(&a));
        a.key(key(KeyCode::Char('e')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(draft(&a, "chief"), "and PR 13");
        assert_eq!(picked(&a), "m2".parse().ok());
        assert!(footer(&a).contains("Enter replaces m2"), "{}", footer(&a));
        assert!(!footer(&a).contains("Alt-Enter"), "{}", footer(&a));
        let title = text(&input(&mut a, 60, 4).0[0]);
        assert!(title.contains("╭─ editing m2 ─"), "{title}");
        type_text(&mut a, " first");
        let effects = a.key(key(KeyCode::Enter));
        let [Effect::Send(agent, p)] = &effects[..] else {
            panic!("no send: {effects:?}")
        };
        assert_eq!(agent, "chief");
        assert_eq!(
            (p.edits.as_deref(), p.to.as_deref(), p.reply_to.as_deref()),
            (Some("m2"), None, None)
        );
        assert_eq!(p.body, "and PR 13 first");
        // The daemon took it: the new message arrives, the old one goes, and nothing stays picked or in the box.
        a.update(Update::Sent("chief".into(), Ok("m5 sent".into())));
        let mut new = message("m5", "@ada", "chief", "and PR 13 first");
        new.edits = "m2".parse().ok();
        a.update(Update::Message("chief".into(), new));
        set_untaken(&mut a, &["m4", "m5"]);
        let ids: Vec<String> = headers(&mut a);
        assert_eq!(ids, ["m1", "m3", "m4", "m5"]);
        assert_eq!((picked(&a), editing(&a)), (None, None));
        assert_eq!(draft(&a, "chief"), "");
        let rows: Vec<String> = screen(&mut a, 60, 40);
        assert!(
            rows.iter()
                .any(|row| row.contains("edited · not yet seen") && row.ends_with("m5")),
            "{rows:?}"
        );
        // The replaced message does not come back with an earlier page.
        a.update(Update::Message(
            "chief".into(),
            message("m2", "@ada", "chief", "and PR 13"),
        ));
        assert_eq!(headers(&mut a).len(), 4);
        // Nor is one shown that history marks as replaced, whether or not its edit is on this page.
        let mut withdrawn = message("m9", "@ada", "chief", "another text");
        withdrawn.withdrawn = true;
        a.update(Update::Message("chief".into(), withdrawn));
        assert_eq!(headers(&mut a).len(), 4);
        // Once taken, an edited message still says so.
        set_untaken(&mut a, &["m4"]);
        let rows: Vec<String> = screen(&mut a, 60, 40);
        assert!(rows
            .iter()
            .any(|row| row.contains("  edited") && row.ends_with("m5")));
    }

    #[test]
    fn e_says_why_when_a_message_cannot_be_edited() {
        let mut a = with_untaken();
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "j k pick a message, then e edits it");
        pick_message(&mut a, "m3");
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "only your own messages can be edited");
        pick_message(&mut a, "m1");
        assert!(!footer(&a).contains("· e edit ·"), "{}", footer(&a));
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "m1 has been seen; it can no longer be edited");
        // A draft in the box is not written over.
        leave_draft(&mut a, "chief", "half a thought");
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "the box has a draft; send or clear it first");
        assert_eq!(draft(&a, "chief"), "half a thought");
        assert_eq!(a.common.mode, Mode::Normal);
        // Probe the transient target too: the next key clears the fault before acting.
        assert_eq!(editing(&a), None);
        a.key(key(KeyCode::Char('i')));
        let next = enter_sends(&mut a);
        assert_eq!(
            (next.edits, next.to.as_deref(), next.body.as_str()),
            (None, Some("chief"), "half a thought")
        );
        // Nor is a message with a picture edited.
        let mut a = app(Kind::Talk);
        let mut photo = message("m4", "@me", "chief", "a photo");
        photo.images = vec![atm_core::message::Image {
            number: 1,
            media_type: "image/png".into(),
            bytes: 10,
        }];
        receive(&mut a, [photo]);
        set_untaken(&mut a, &["m4"]);
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "m4 has a picture; it cannot be edited yet");
        // Trace has no edit action.
        let mut trace = app(Kind::Trace);
        assert!(trace.key(key(KeyCode::Char('e'))).is_empty());
        assert_eq!(footer(&trace), footer(&app(Kind::Trace)));
    }

    #[test]
    fn an_edit_stays_until_it_is_sent_or_dropped() {
        let mut a = with_untaken();
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        type_text(&mut a, " too");
        // Esc leaves the box and keeps the edit: the message stays picked, and j and k do not move off it.
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(editing(&a), "m4".parse().ok());
        assert!(footer(&a).contains("editing m4"), "{}", footer(&a));
        for c in ['k', 'j', 'G'] {
            a.key(key(KeyCode::Char(c)));
            assert_eq!(picked(&a), "m4".parse().ok(), "{c}");
        }
        // i, e and r all go back into the box, with the edit as it was.
        for c in ['i', 'e', 'r'] {
            a.key(key(KeyCode::Char(c)));
            assert_eq!(a.common.mode, Mode::Insert, "{c}");
            assert_eq!(draft(&a, "chief"), "also the lints too");
            assert!(
                footer(&a).contains("Enter replaces m4"),
                "{c}: {}",
                footer(&a)
            );
            a.key(key(KeyCode::Esc));
        }
        // A second Esc drops it: nothing picked, the box empty, the message as it was.
        a.key(key(KeyCode::Esc));
        assert_eq!((picked(&a), editing(&a)), (None, None));
        assert!(draft(&a, "chief").is_empty());
        assert!(screen(&mut a, 60, 30)
            .iter()
            .any(|r| r.trim() == "▎ also the lints"));

        // Another agent shown drops it too.
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        a.key(key(KeyCode::Esc));
        a.common.focus = Some("reviewer".into());
        a.switched();
        assert_eq!(editing(&a), None);
        assert!(draft(&a, "chief").is_empty());
    }

    #[test]
    fn an_edit_of_a_message_taken_meanwhile_becomes_an_ordinary_draft() {
        let mut a = with_untaken();
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        type_text(&mut a, " too");
        // The agent takes m4 before Enter: nothing is sent, and the text stays.
        set_untaken(&mut a, &["m2"]);
        assert!(a.key(key(KeyCode::Enter)).is_empty());
        assert_eq!(
            fault(&a),
            "the agent has seen that message; Enter sends this as a new one"
        );
        assert_eq!((picked(&a), editing(&a)), (None, None));
        assert_eq!(draft(&a, "chief"), "also the lints too");
        let effects = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = &effects[..] else {
            panic!("no send: {effects:?}")
        };
        assert_eq!((p.edits.as_deref(), p.to.as_deref()), (None, Some("chief")));

        // The daemon refuses an edit: a message handed to the agent's program cannot be taken back, though it
        // still says `not yet seen`. The text stays, and the next Enter sends it as a new message.
        let mut a = with_untaken();
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        type_text(&mut a, "!");
        assert_eq!(a.key(key(KeyCode::Enter)).len(), 1);
        a.update(Update::Sent(
            "chief".into(),
            Err("m4 has already been taken".into()),
        ));
        assert_eq!(draft(&a, "chief"), "also the lints!");
        assert_eq!(
            fault(&a),
            "m4 has already been taken; Enter sends it as a new one"
        );
        assert_eq!((editing(&a), picked(&a)), (None, None));
        let effects = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, p)] = &effects[..] else {
            panic!("no send: {effects:?}")
        };
        assert_eq!((p.edits.as_deref(), p.to.as_deref()), (None, Some("chief")));
    }

    #[test]
    fn my_message_the_agent_has_not_taken_says_not_yet_seen() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "@ada", "chief", "look at PR 12"),
                message("m2", "@ada", "chief", "and PR 13"),
                message("m3", "chief", "@ada", "on it"),
            ],
        );
        let header = |a: &mut App, id: &str| {
            screen(a, 60, 35)
                .into_iter()
                .skip_while(|r| !(r.contains("Jan") || r.contains("Dec"))) // The date rule precedes the headers.
                .find(|r| r.ends_with(id))
                .unwrap()
        };
        set_untaken(&mut a, &["m2"]);
        assert!(!header(&mut a, "m1").contains("not yet seen"));
        assert!(
            header(&mut a, "m2").contains("  not yet seen") && header(&mut a, "m2").ends_with("m2"),
            "{}",
            header(&mut a, "m2")
        );
        // Taken: it goes.
        set_untaken(&mut a, &[]);
        assert!(!header(&mut a, "m2").contains("not yet seen"));
    }

    #[test]
    fn a_reply_quotes_what_it_answers_unless_that_is_right_above() {
        let mut a = app(Kind::Talk);
        let reply = |id: &str, to: &str| {
            let mut m = message(id, "chief", "@me", "It is intentional.");
            m.reply_to = to.parse().ok();
            m
        };
        receive(
            &mut a,
            [
                message("m1", "@me", "chief", "and the 0042 migration?\nsecond line"),
                message("m2", "@me", "chief", "also: is PR 13 rebased yet?"),
                reply("m3", "m1"),
                reply("m4", "m3"),
                reply("m5", "m900"),
            ],
        );
        let rows: Vec<String> = screen(&mut a, 60, 40);
        let quotes: Vec<&String> = rows.iter().filter(|r| r.contains("╭ ")).collect();
        // m3 answers m1, two above: quoted by its first line. m4 answers m3, right above: not quoted. m5 answers a
        // message the pane does not hold: named by its id.
        assert_eq!(quotes.len(), 2, "{rows:?}");
        assert!(
            quotes[0].contains("╭ @me") && quotes[0].ends_with("and the 0042 migration?"),
            "{}",
            quotes[0]
        );
        assert!(quotes[1].ends_with("╭ re m900"), "{}", quotes[1]);
        // One line for the day, since every message here is of the same day.
        assert_eq!(
            rows.iter()
                .filter(|r| r.trim_start().starts_with("──"))
                .count(),
            1
        );
    }

    #[test]
    fn the_box_and_conversation_fill_wide_and_narrow_panes() {
        let mut a = app(Kind::Talk);
        receive(&mut a, [message("m1", "chief", "@me", &"word ".repeat(80))]);
        for (pane, pad) in [(270, 2), (150, 2), (40, 2), (39, 1), (30, 1), (20, 0)] {
            let rows = screen(&mut a, pane, 45);
            let day = rows
                .iter()
                .position(|r| r.contains("Jan") || r.contains("Dec"))
                .unwrap();
            let edge_at = rows.iter().rposition(|r| r.contains('╭')).unwrap();
            let rows = &rows[day..edge_at];
            let bar = " ".repeat(pad) + "▎ ";
            assert!(rows[2].starts_with(&bar));
            let edge = text(&input(&mut a, pane, 3).0[0]);
            assert_eq!(width(&edge), pane - pad);
            assert_eq!(width(&edge) - width(edge.trim_start()), pad);
            assert!(body_rows(&a, pane)
                .iter()
                .all(|row| row.width() <= pane - pad));
            let header = &rows[2];
            assert_eq!(header.ends_with("m1"), pane >= IDS_FROM);
            if pane >= IDS_FROM {
                assert_eq!(width(header), width(&edge) - 2);
            }
        }
    }

    #[test]
    fn updates_for_another_agent_are_dropped() {
        let mut t = app(Kind::Talk);
        t.update(Update::Message(
            "reviewer".into(),
            message("m1", "reviewer", "@me", "x"),
        ));
        assert!(headers(&mut t).is_empty());
        t.update(Update::Message(
            "chief".into(),
            message("m1", "chief", "@me", "x"),
        ));
        t.update(Update::Message(
            "chief".into(),
            message("m1", "chief", "@me", "x"),
        ));
        assert_eq!(headers(&mut t).len(), 1, "a message is shown once");
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// A picture as the clipboard reader hands it over: a file in `dir`, of the size it is said to be.
    fn png(dir: &tempfile::TempDir, name: &str, bytes: u64) -> Picture {
        let path = dir.path().join(name);
        std::fs::write(&path, picture::PNG).unwrap();
        Picture {
            path,
            media_type: "image/png",
            bytes,
        }
    }

    fn bottom_edge(a: &mut App, pane: usize) -> String {
        text(input(a, pane, 3).0.last().unwrap())
    }

    fn space(a: &mut App, now: u64) -> Vec<Effect> {
        a.key_at(key(KeyCode::Char(' ')), now)
    }

    #[test]
    fn dictation_waits_for_its_text_then_appends_without_sending() {
        for (initial, expected, stop) in [
            ("", "spoken words", KeyCode::Char(' ')),
            ("draft", "draft spoken words", KeyCode::Enter),
            ("draft\n", "draft\nspoken words", KeyCode::Enter),
        ] {
            let mut a = app(Kind::Talk);
            leave_draft(&mut a, "chief", initial);
            assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
            let footer = text(&a.footer(100).0);
            assert!(footer.starts_with("NORMAL  ● recording "));
            assert!(footer.ends_with(" · Space stops · Esc drops it"));
            for other in ['j', 'K', 'i', 's', ':', '?'] {
                assert!(a.key(key(KeyCode::Char(other))).is_empty());
                assert!(a.dictating());
            }
            assert_eq!(a.common.agent(), Some("chief"));
            assert!(
                a.tick(1_000).is_empty(),
                "a tap keeps recording with no repeats"
            );
            assert_eq!(a.key_at(key(stop), 1_000), [Effect::KeepDictation(1)]);
            assert_eq!(
                text(&a.footer(100).0),
                "NORMAL  turning speech into text… · Esc drops it"
            );
            assert!(a.key(key(KeyCode::Enter)).is_empty());
            assert_eq!(draft(&a, "chief"), initial);
            assert!(a
                .update(Update::Dictated(1, Ok("spoken words".into())))
                .is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
            assert_eq!(draft(&a, "chief"), expected);
            type_text(&mut a, "i!");
            assert_eq!(draft(&a, "chief"), format!("{expected}!"));
        }
    }

    #[test]
    fn repeat_turns_a_tap_into_a_hold_and_silence_finishes_it() {
        let mut a = app(Kind::Talk);
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        assert!(a.tick(399).is_empty(), "not yet a hold");
        assert!(space(&mut a, 400).is_empty());
        assert!(text(&a.footer(100).0).ends_with(" · let go to finish · Esc drops it"));
        for now in (430..=1_000).step_by(30) {
            assert!(a.tick(now).is_empty());
            assert!(
                space(&mut a, now).is_empty(),
                "a held repeat must not finish the recording"
            );
        }
        assert_eq!(a.held_space_left(1_299), Some(1));
        assert!(a.tick(1_299).is_empty());
        assert_eq!(a.tick(1_300), [Effect::KeepDictation(1)]);
        assert_eq!(a.held_space_left(1_300), None);
        assert!(a.tick(1_301).is_empty());

        // Ignore Space while waiting, but remember it. Neither a tail repeat on return nor
        // the next repeat 299 ms later gets a fresh recording.
        assert!(space(&mut a, 1_310).is_empty());
        a.update(Update::Dictated(1, Ok("kept words".into())));
        assert!(space(&mut a, 1_320).is_empty());
        assert!(space(&mut a, 1_619).is_empty());
        assert_eq!(space(&mut a, 1_919), [Effect::StartDictation(2)]);
    }

    #[test]
    fn enter_finishes_even_a_held_recording() {
        let mut a = app(Kind::Talk);
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        assert!(space(&mut a, 400).is_empty());
        assert_eq!(
            a.key_at(key(KeyCode::Enter), 410),
            [Effect::KeepDictation(1)]
        );
        assert!(a.tick(700).is_empty());
    }

    #[test]
    fn dictation_cancels_in_both_modes_and_ignores_a_late_result() {
        let mut a = app(Kind::Talk);
        for id in 1..=2 {
            let start = id * 1_000;
            assert_eq!(space(&mut a, start), [Effect::StartDictation(id)]);
            assert!(space(&mut a, start + 400).is_empty());
            if id == 2 {
                a.update(Update::Transcribing(id));
                assert!(text(&a.footer(100).0).contains("turning speech into text"));
                assert!(a
                    .update(Update::Dictated(1, Ok("discarded".into())))
                    .is_empty());
                assert!(a.dictating());
            }
            assert_eq!(a.key(key(KeyCode::Esc)), [Effect::DropDictation(id)]);
            assert_eq!(a.common.mode, Mode::Normal);
            assert!(a
                .update(Update::Dictated(id, Ok("too late".into())))
                .is_empty());
            assert_eq!(draft(&a, "chief"), "");
        }
        assert_eq!(space(&mut a, 3_000), [Effect::StartDictation(3)]);
        a.update(Update::Dictated(3, Err("heard nothing".into())));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(text(&a.footer(100).0), "NORMAL  heard nothing");
        assert_eq!(draft(&a, "chief"), "");
    }

    #[test]
    fn live_dictation_replaces_its_own_words_and_the_final_pass_settles_them() {
        let mut a = app(Kind::Talk);
        leave_draft(&mut a, "chief", "draft");
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        a.update(Update::DictationPreview(1, "first reading".into()));
        assert_eq!(draft(&a, "chief"), "draft first reading");
        a.update(Update::DictationPreview(1, "new reading at the end".into()));
        assert_eq!(draft(&a, "chief"), "draft new reading at the end");
        let (rows, cursor) = input(&mut a, 22, 3);
        assert!(rows.iter().any(|row| text(row).contains("at the end")));
        assert!(cursor.is_none(), "the live box is not entered");
        assert!(a.dictating());
        assert_eq!(
            a.key_at(key(KeyCode::Enter), 5_000),
            [Effect::KeepDictation(1)]
        );
        a.update(Update::DictationPreview(1, "overtaken".into()));
        assert_eq!(draft(&a, "chief"), "draft new reading at the end");
        assert!(a
            .update(Update::Dictated(1, Ok("final reading".into())))
            .is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(draft(&a, "chief"), "draft final reading");
    }

    #[test]
    fn the_dictation_box_is_lit_from_an_empty_start_through_the_final_pass() {
        let mut a = app(Kind::Talk);
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        let lit_rows =
            |a: &mut App| {
                let (rows, cursor) = input(a, 40, 2);
                assert!(cursor.is_none());
                for row in &rows {
                    let edge = row
                        .spans
                        .iter()
                        .find(|s| s.content.contains(['╭', '│', '╰']))
                        .unwrap();
                    assert_eq!(edge.style, cell_style(GREEN));
                }
                rows[1..rows.len() - 1]
                    .iter()
                    .map(|row| {
                        let s = text(row);
                        let content = s.trim().trim_matches('│').trim();
                        if !content.is_empty() {
                            assert!(row.spans.iter().any(|s| s.content.trim() == content
                                && s.style == cell_style(Style::new())));
                        }
                        content.to_owned()
                    })
                    .collect::<Vec<_>>()
            };
        assert_eq!(lit_rows(&mut a), [""]);
        a.update(Update::DictationPreview(1, "first\nsecond\nthird".into()));
        assert_eq!(lit_rows(&mut a), ["second", "third"]);
        assert_eq!(
            a.key_at(key(KeyCode::Enter), 5_000),
            [Effect::KeepDictation(1)]
        );
        assert_eq!(lit_rows(&mut a), ["second", "third"]);
    }

    #[test]
    fn the_unspoken_draft_wraps_before_the_first_preview_and_other_agents_stay_dim() {
        let mut a = app(Kind::Talk);
        leave_draft(&mut a, "chief", "first\nsecond\nthird");
        leave_draft(&mut a, "reviewer", "another draft");
        space(&mut a, 0);
        let (rows, cursor) = input(&mut a, 40, 2);
        assert!(cursor.is_none());
        assert_eq!(rows[0].spans[1].style, cell_style(GREEN));
        assert_eq!(rows[1].spans[2].content, "second");
        assert_eq!(rows[2].spans[2].content, "third");
        a.common.focus = Some("reviewer".into());
        a.switched();
        let (idle, cursor) = input(&mut a, 40, 2);
        assert!(cursor.is_none());
        assert_eq!(idle[0].spans[1].style, cell_style(DIM));
        assert!(idle[1]
            .spans
            .iter()
            .any(|s| s.style == cell_style(DIM) && s.content.contains("another draft")));
        a.update(Update::DictationPreview(1, "still for chief".into()));
        assert_eq!(input(&mut a, 40, 2), (idle, None));
    }

    #[test]
    fn escape_restores_the_exact_base_after_a_preview_even_while_waiting() {
        for base in [None, Some("  draft\n  ")] {
            for waiting in [false, true] {
                let mut a = app(Kind::Talk);
                if let Some(base) = base {
                    leave_draft(&mut a, "chief", base);
                }
                space(&mut a, 0);
                a.update(Update::DictationPreview(1, "some words".into()));
                if let Some(base) = base {
                    assert_eq!(draft(&a, "chief"), format!("{base}some words"));
                }
                if waiting {
                    a.key_at(key(KeyCode::Enter), 3_000);
                }
                assert_eq!(a.key(key(KeyCode::Esc)), [Effect::DropDictation(1)]);
                a.update(Update::DictationPreview(1, "late preview".into()));
                a.update(Update::Dictated(1, Ok("late final".into())));
                assert_eq!(draft(&a, "chief"), base.unwrap_or_default());
                assert_eq!(a.common.mode, Mode::Normal);
            }
        }
    }

    #[test]
    fn a_failed_final_keeps_the_preview_and_returns_to_vim_normal_with_the_fault() {
        let Some(mut a) = vim_app() else { return };
        leave_draft(&mut a, "chief", "draft");
        space(&mut a, 0);
        a.update(Update::DictationPreview(1, "kept words".into()));
        a.key_at(key(KeyCode::Enter), 3_000);
        assert!(a
            .update(Update::Dictated(1, Err("heard nothing".into())))
            .is_empty());
        assert_eq!(draft(&a, "chief"), "draft kept words");
        assert_eq!(box_tag(&a), "NORMAL");
        assert_eq!(input(&mut a, 60, 4).1, Some(Position::new(19, 1)));
        let line = a.footer(100).0;
        assert_eq!(text(&line), "NORMAL  heard nothing");
        assert_eq!(line.spans.last().unwrap().style.fg, RED.fg);
        // A pending Vim command can also say NORMAL, but would consume the space itself.
        assert!(matches!(
            space(&mut a, 4_000).as_slice(),
            [Effect::StartDictation(_)]
        ));
    }

    #[test]
    fn failed_dictation_and_plain_box_both_report_their_reason() {
        let mut a = app(Kind::Talk);
        let _dir = simulate_old_nvim(&mut a);
        space(&mut a, 0);
        a.update(Update::DictationPreview(1, "kept words".into()));
        a.key_at(key(KeyCode::Enter), 3_000);
        a.update(Update::Dictated(1, Err("heard nothing".into())));
        assert_eq!(draft(&a, "chief"), "kept words");
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(
            text(&a.footer(120).0),
            format!("NORMAL  heard nothing; {OLD_NVIM_NOTE}")
        );
    }

    #[test]
    fn a_failed_final_on_another_agent_keeps_the_original_preview_and_the_fault() {
        let mut a = app(Kind::Talk);
        space(&mut a, 0);
        a.update(Update::DictationPreview(1, "kept for chief".into()));
        a.key_at(key(KeyCode::Enter), 3_000);
        a.common.focus = Some("reviewer".into());
        a.switched();
        a.update(Update::Dictated(1, Err("failed to transcribe".into())));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(draft(&a, "chief"), "kept for chief");
        assert_eq!(draft(&a, "reviewer"), "");
        assert_eq!(text(&a.footer(100).0), "NORMAL  failed to transcribe");
    }

    #[test]
    fn dictation_keeps_following_but_stores_words_for_the_original_agent() {
        for waiting in [false, true] {
            let mut a = app(Kind::Talk);
            leave_draft(&mut a, "chief", "first draft");
            leave_draft(&mut a, "reviewer", "other draft");
            assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
            if waiting {
                assert_eq!(a.key(key(KeyCode::Enter)), [Effect::KeepDictation(1)]);
            }
            a.common.focus = Some("reviewer".into());
            a.switched();
            assert_eq!(a.common.agent(), Some("reviewer"));
            assert!(a.dictating());
            if !waiting {
                a.update(Update::DictationPreview(1, "different words so far".into()));
                assert_eq!(draft(&a, "chief"), "first draft different words so far");
                assert_eq!(draft(&a, "reviewer"), "other draft");
                assert_eq!(space(&mut a, 3_000), [Effect::KeepDictation(1)]);
            }
            assert!(a
                .update(Update::Dictated(1, Ok("spoken words".into())))
                .is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
            assert_eq!(draft(&a, "chief"), "first draft spoken words");
            assert_eq!(draft(&a, "reviewer"), "other draft");
            assert_eq!(text(&a.footer(30).0), "the words are in chief's draft");
            a.common.focus = Some("chief".into());
            a.switched();
            assert!(text(&input(&mut a, 80, 3).0[1]).contains("first draft spoken words"));
        }
    }

    #[test]
    fn dictation_keeps_the_words_even_after_the_agent_goes_and_fits_the_notice() {
        let id = "long-agent-name-for-the-footer";
        let mut a = App::new(Kind::Talk, Some(id.into()), true);
        a.test_box(None);
        statuses(&mut a, |agents| {
            agents.push(status(id, atm_protocol::Work::Idle))
        });
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        statuses(&mut a, |agents| agents.retain(|a| a.id != id));
        assert_eq!(
            a.common.agent(),
            Some(id),
            "a pinned conversation can still be shown"
        );
        assert!(a
            .update(Update::Dictated(1, Ok("kept words".into())))
            .is_empty());
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(draft(&a, id), "kept words");
        assert_eq!(text(&a.footer(30).0), "the words are in long…'s draft");
    }

    #[test]
    fn only_plain_space_starts_dictation_and_only_in_talk_normal_mode() {
        for kind in [Kind::Agents, Kind::Trace] {
            let mut a = app(kind);
            assert!(space(&mut a, 0).is_empty());
            assert!(!a.dictating());
        }
        let mut a = app(Kind::Talk);
        for key in [ctrl(' '), alt(KeyCode::Char(' '))] {
            assert!(a.key_at(key, 0).is_empty());
            assert!(!a.dictating());
        }
        a.key(key(KeyCode::Char('i')));
        assert!(space(&mut a, 0).is_empty());
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(draft(&a, "chief"), " ");
    }

    #[test]
    fn a_quick_request_leaves_every_vim_mode_with_the_old_draft_kept() {
        use crate::chat::tmux::TalkRequest;

        let Some(mut a) = vim_app() else { return };
        for (keys, mode) in [
            ("", "INSERT"),
            ("v", "VISUAL"),
            ("R", "REPLACE"),
            ("f", "NORMAL"),
        ] {
            a.key(key(KeyCode::Char('i')));
            if keys.is_empty() {
                a.paste("old draft");
            } else {
                a.key(key(KeyCode::Esc));
                type_text(&mut a, keys);
            }
            assert_eq!(box_tag(&a), mode, "{keys}");
            assert_eq!(
                a.talk_request(TalkRequest::Quick),
                [Effect::CreateQuickSeat]
            );
            // j would itself take insert/replace back to normal. Observe these *before* re-entry.
            if matches!(mode, "INSERT" | "REPLACE") {
                assert!(a.vim_idle(), "Vim left {mode} before opening the chooser");
            }
            assert_eq!(a.common.mode, Mode::CreatingSeat(Some(String::new())));
            assert_eq!(draft(&a, "chief"), "old draft");
            a.update(Update::SeatCreated(Err("refused".into())));
            a.key(key(KeyCode::Char('j')));
            type_text(&mut a, "0x");
            assert_eq!(
                draft(&a, "chief"),
                "ld draft",
                "from {mode} the next keys are normal-mode commands"
            );
            a.key(key(KeyCode::Char('u')));
            a.key(key(KeyCode::Esc));
        }
    }

    #[test]
    fn space_is_still_vims_key_during_insert_or_a_pending_vim_command() {
        let Some(mut a) = vim_app() else { return };
        type_text(&mut a, "iword");
        assert!(space(&mut a, 0).is_empty());
        assert_eq!(box_tag(&a), "INSERT");
        assert_eq!(draft(&a, "chief"), "word ");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "0f");
        assert_eq!(box_tag(&a), "NORMAL");
        assert!(space(&mut a, 500).is_empty());
        assert!(!a.dictating());
    }

    #[test]
    fn dictated_text_returns_to_vim_normal_at_the_end_and_can_be_extended_or_sent() {
        let Some(mut a) = vim_app() else { return };
        a.key(key(KeyCode::Char('i')));
        a.paste("old text");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "0");
        assert_eq!(box_tag(&a), "NORMAL");
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        assert_eq!(
            a.key_at(key(KeyCode::Enter), 1_000),
            [Effect::KeepDictation(1)]
        );
        assert!(a
            .update(Update::Dictated(1, Ok("spoken words".into())))
            .is_empty());
        assert_eq!(box_tag(&a), "NORMAL");
        assert_eq!(
            a.common.mode,
            Mode::Insert,
            "the box takes the keys in Vim normal mode"
        );
        assert_eq!(input(&mut a, 60, 4).1, Some(Position::new(24, 1)));
        type_text(&mut a, "a!");
        a.key(key(KeyCode::Esc));
        assert_eq!(draft(&a, "chief"), "old text spoken words!");

        assert_eq!(space(&mut a, 2_000), [Effect::StartDictation(2)]);
        assert!(space(&mut a, 2_400).is_empty());
        assert_eq!(a.tick(2_700), [Effect::KeepDictation(2)]);
        assert!(a.update(Update::Dictated(2, Ok("more".into()))).is_empty());
        assert_eq!(box_tag(&a), "NORMAL");
        let effects = a.key(key(KeyCode::Enter));
        let [Effect::Send(_, params)] = effects.as_slice() else {
            panic!("expected a send")
        };
        assert_eq!(params.body, "old text spoken words! more");
    }

    #[test]
    fn ctrl_v_or_a_paste_without_text_asks_for_the_clipboards_picture_only_in_the_box() {
        let mut a = app(Kind::Talk);
        // In the conversation Ctrl-V is no key, and a paste that brings nothing is nothing.
        assert_eq!(a.key(ctrl('v')), Vec::new());
        assert_eq!(a.paste(""), Vec::new());
        a.key(key(KeyCode::Char('i')));
        let wanted = vec![Effect::Picture("chief".into())];
        assert_eq!(a.key(ctrl('v')), wanted);
        // The terminal's own paste key, with a picture on the clipboard, brings no text.
        assert_eq!(a.paste(""), wanted);
        assert_eq!(draft(&a, "chief"), "", "neither typed anything");
        // A paste with text is still text, and the `:` line takes no picture.
        assert_eq!(a.paste("x"), Vec::new());
        assert_eq!(draft(&a, "chief"), "x");
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Char(':')));
        assert_eq!(a.paste(""), Vec::new());
    }

    #[test]
    fn a_pasted_picture_is_a_label_in_the_draft_named_on_the_box_and_sent_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(Kind::Talk);
        let plain = bottom_edge(&mut a, 70);
        type_text(&mut a, "ilook at ");
        let first = png(&dir, "a.png", 245_760);
        let second = png(&dir, "b.png", 2_000);
        a.update(Update::Picture("chief".into(), Ok(first.clone())));
        type_text(&mut a, " and ");
        a.update(Update::Picture("chief".into(), Ok(second.clone())));
        assert_eq!(draft(&a, "chief"), "look at [Image #1] and [Image #2]");

        // The box's bottom edge names what goes with the draft; too narrow for that, how many.
        let edge = bottom_edge(&mut a, 70);
        let names = "╰─ Image #1  PNG  240 KB · Image #2  PNG  2 KB ─";
        assert!(edge.trim_start().starts_with(names), "{edge}");
        assert!(edge.ends_with("─╯"), "{edge}");
        assert_eq!(width(&edge), width(&plain));
        assert!(bottom_edge(&mut a, 30).contains("╰─ 2 pictures ─"));
        assert!(!bottom_edge(&mut a, 14).contains("pictures"));
        // It stays named when the box is left with the draft in it.
        a.key(key(KeyCode::Esc));
        assert!(bottom_edge(&mut a, 70).contains(names));

        // Another agent's draft has none of them.
        a.common.focus = Some("reviewer".into());
        a.switched();
        assert_eq!(bottom_edge(&mut a, 70), plain);
        a.common.focus = Some("chief".into());
        a.switched();

        // A label deleted, even in part, takes its picture off the draft.
        a.key(key(KeyCode::Char('i')));
        a.key(key(KeyCode::Backspace));
        assert_eq!(draft(&a, "chief"), "look at [Image #1] and [Image #2");
        let edge = bottom_edge(&mut a, 70);
        assert!(edge.contains("╰─ Image #1  PNG  240 KB ─"), "{edge}");
        assert!(!edge.contains("Image #2"), "{edge}");

        // The message names the pictures whose labels it still has, by their files.
        let sent = a.key(key(KeyCode::Enter));
        let [Effect::Send(agent, p)] = sent.as_slice() else {
            panic!("expected one message")
        };
        assert_eq!(p.body, "look at [Image #1] and [Image #2");
        let path = first.path.to_string_lossy().into_owned();
        assert_eq!(p.images, [SendImage { number: 1, path }]);
        assert!(text(&a.footer(80).0).contains("sending draft"));
        assert!(
            a.key(key(KeyCode::Enter)).is_empty(),
            "one pending send per draft"
        );
        assert!(first.path.exists() && second.path.exists());
        a.update(Update::Sent(
            agent.clone(),
            Err("recipient refused images".into()),
        ));
        assert_eq!(draft(&a, "chief"), p.body);
        assert!(first.path.exists() && second.path.exists());
        assert!(text(&a.footer(80).0).contains("recipient refused images"));
        assert_eq!(a.key(key(KeyCode::Enter)), sent);
        a.update(Update::Sent(agent.clone(), Ok("m1 sent to chief".into())));
        assert!(!first.path.exists() && !second.path.exists());

        // The next draft starts again at one.
        assert_eq!(bottom_edge(&mut a, 70), plain);
        a.update(Update::Picture("chief".into(), Ok(png(&dir, "c.png", 100))));
        assert_eq!(draft(&a, "chief"), "[Image #1]");
    }

    #[test]
    fn picture_limits_only_count_labels_still_in_the_draft() {
        let cases = [
            (
                vec![100; MAX_IMAGE_COUNT + 1],
                format!("at most {MAX_IMAGE_COUNT} pictures"),
            ),
            (
                vec![MAX_IMAGE_TOTAL / 2, MAX_IMAGE_TOTAL / 2, 100],
                "20 MB total limit".into(),
            ),
        ];
        for (sizes, error) in cases {
            let mut a = app(Kind::Talk);
            let dir = tempfile::tempdir().unwrap();
            a.key(key(KeyCode::Char('i')));
            for (i, &bytes) in sizes.iter().enumerate() {
                let picture = png(&dir, &format!("{i}.png"), bytes);
                a.update(Update::Picture("chief".into(), Ok(picture)));
            }
            let original = draft(&a, "chief");
            assert!(a.key(key(KeyCode::Enter)).is_empty());
            assert!(text(&a.footer(80).0).contains(&error));
            assert_eq!(draft(&a, "chief"), original);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), sizes.len());
            // Break the final label. The remaining images are exactly at the limit in each case.
            a.key(key(KeyCode::Backspace));
            let sent = a.key(key(KeyCode::Enter));
            let [Effect::Send(_, params)] = sent.as_slice() else {
                panic!("expected a send at the limit")
            };
            assert_eq!(params.images.len(), sizes.len() - 1);
        }
    }

    #[test]
    fn send_results_do_not_touch_a_new_draft_or_another_agents_draft() {
        let mut a = app(Kind::Talk);
        type_text(&mut a, "ichief draft");
        assert!(
            matches!(a.key(key(KeyCode::Enter)).as_slice(), [Effect::Send(agent, _)] if agent == "chief")
        );
        a.paste(" written while sending");
        a.common.focus = Some("reviewer".into());
        a.switched();
        a.paste("reviewer draft");
        assert!(
            matches!(a.key(alt(KeyCode::Enter)).as_slice(), [Effect::Send(agent, _)] if agent == "reviewer")
        );
        // Each agent's box holds only what was written since its Enter.
        assert_eq!(draft(&a, "chief"), " written while sending");
        assert_eq!(draft(&a, "reviewer"), "");
        a.update(Update::Sent("chief".into(), Ok("m1 sent to chief".into())));
        assert_eq!(draft(&a, "chief"), " written while sending");
        a.update(Update::Sent(
            "reviewer".into(),
            Err("agent is offline".into()),
        ));
        assert!(text(&a.footer(80).0).contains("agent is offline"));
        assert_eq!(draft(&a, "reviewer"), "reviewer draft");
        assert!(
            matches!(a.key(alt(KeyCode::Enter)).as_slice(), [Effect::Send(agent, _)] if agent == "reviewer")
        );
        a.common.focus = Some("chief".into());
        a.switched();
        a.update(Update::Sent(
            "reviewer".into(),
            Ok("m2 sent to reviewer".into()),
        ));
        assert_eq!(draft(&a, "reviewer"), "");
        assert_eq!(draft(&a, "chief"), " written while sending");
    }

    /// Enter in the box, as the keys do it: the one send it makes.
    fn enter_sends(a: &mut App) -> SendParams {
        let mut sent = a.key(key(KeyCode::Enter));
        let Some(Effect::Send(_, params)) = sent.pop().filter(|_| sent.is_empty()) else {
            panic!("expected one send")
        };
        params
    }

    #[test]
    fn a_key_after_enter_starts_a_new_draft_whatever_the_send_comes_to() {
        for vim in [false, true] {
            for refused in [false, true] {
                let mut a = match vim {
                    true => match vim_app() {
                        Some(a) => a,
                        None => return,
                    },
                    false => app(Kind::Talk),
                };
                type_text(&mut a, "ihello");
                assert_eq!(enter_sends(&mut a).body, "hello");
                // The text is the send's now: the box is empty at once, and the next key starts a new draft.
                assert_eq!(draft(&a, "chief"), "", "vim: {vim}");
                type_text(&mut a, "'");
                assert_eq!(draft(&a, "chief"), "'", "vim: {vim}");
                assert!(text(&a.footer(80).0).contains("sending draft"));
                assert!(a.key(key(KeyCode::Enter)).is_empty(), "one send in flight");
                assert_eq!(fault(&a), "still sending this draft");
                if refused {
                    // It comes back in front of what was typed meanwhile, to be sent again.
                    a.update(Update::Sent("chief".into(), Err("agent is offline".into())));
                    assert_eq!(draft(&a, "chief"), "hello'", "vim: {vim}");
                    type_text(&mut a, "!");
                    assert_eq!(enter_sends(&mut a).body, "hello'!", "vim: {vim}");
                } else {
                    a.update(Update::Sent("chief".into(), Ok("m1 sent to chief".into())));
                    assert_eq!(draft(&a, "chief"), "'", "vim: {vim}");
                    type_text(&mut a, "!");
                    assert_eq!(enter_sends(&mut a).body, "'!", "vim: {vim}");
                }
            }
        }
    }

    #[test]
    fn in_the_vim_box_a_draft_begun_on_vims_keys_after_enter_is_new_too() {
        let Some(mut a) = vim_app() else { return };
        type_text(&mut a, "ione two");
        a.key(key(KeyCode::Esc));
        assert_eq!(enter_sends(&mut a).body, "one two");
        // Vim's buffer went with the text: nothing to move over, to undo back to, or to put.
        type_text(&mut a, "0xup");
        assert_eq!(draft(&a, "chief"), "");
        type_text(&mut a, "inext");
        assert_eq!(draft(&a, "chief"), "next");
        a.update(Update::Sent("chief".into(), Err("agent is offline".into())));
        assert_eq!(draft(&a, "chief"), "one twonext");
        // The box shows what came back, and the next key writes at its end.
        let (rows, _) = input(&mut a, 70, 3);
        assert!(rows.iter().any(|row| text(row).contains("one twonext")));
        type_text(&mut a, "!");
        assert_eq!(draft(&a, "chief"), "one twonext!");
    }

    #[test]
    fn pictures_go_with_the_send_and_one_pasted_meanwhile_gets_its_own_number() {
        for refused in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut a = app(Kind::Talk);
            type_text(&mut a, "ilook at ");
            let first = png(&dir, "a.png", 100);
            let second = png(&dir, "b.png", 200);
            a.update(Update::Picture("chief".into(), Ok(first.clone())));
            let sent = enter_sends(&mut a);
            let image = |number, picture: &Picture| SendImage {
                number,
                path: picture.path.to_string_lossy().into_owned(),
            };
            assert_eq!(sent.images, [image(1, &first)]);
            // The box names no picture now, and one pasted during the flight does not reuse the held number.
            assert!(!bottom_edge(&mut a, 70).contains("Image"));
            a.update(Update::Picture("chief".into(), Ok(second.clone())));
            assert_eq!(draft(&a, "chief"), "[Image #2]");
            assert!(bottom_edge(&mut a, 70).contains("╰─ Image #2  PNG  200 B ─"));
            if refused {
                a.update(Update::Sent("chief".into(), Err("agent is offline".into())));
                assert_eq!(draft(&a, "chief"), "look at [Image #1][Image #2]");
                assert!(first.path.exists() && second.path.exists());
                let again = enter_sends(&mut a);
                assert_eq!(again.images, [image(1, &first), image(2, &second)]);
            } else {
                a.update(Update::Sent("chief".into(), Ok("m1 sent to chief".into())));
                assert_eq!(draft(&a, "chief"), "[Image #2]");
                assert!(!first.path.exists() && second.path.exists());
                assert_eq!(enter_sends(&mut a).images, [image(2, &second)]);
            }
        }
    }

    #[test]
    fn a_refused_edit_comes_back_as_an_ordinary_draft_with_what_was_typed_meanwhile() {
        let mut a = with_untaken();
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        type_text(&mut a, "!");
        assert_eq!(enter_sends(&mut a).edits.as_deref(), Some("m4"));
        type_text(&mut a, "x");
        assert_eq!(draft(&a, "chief"), "x");
        a.update(Update::Sent(
            "chief".into(),
            Err("m4 has already been taken".into()),
        ));
        assert_eq!(draft(&a, "chief"), "also the lints!x");
        assert_eq!(
            fault(&a),
            "m4 has already been taken; Enter sends it as a new one"
        );
        assert_eq!((editing(&a), picked(&a)), (None, None));
        let again = enter_sends(&mut a);
        assert_eq!(
            (again.edits.as_deref(), again.to.as_deref()),
            (None, Some("chief"))
        );

        // While a send is in flight no edit starts, and none is offered: its text could come back into the box.
        a.key(key(KeyCode::Esc));
        pick_message(&mut a, "m2");
        assert!(footer(&a).contains("r reply · y copy"), "{}", footer(&a));
        assert!(!footer(&a).contains("e edit"), "{}", footer(&a));
        a.key(key(KeyCode::Char('e')));
        assert_eq!(fault(&a), "still sending this draft");
        assert_eq!((editing(&a), draft(&a, "chief")), (None, String::new()));
        // After the answer it is offered again.
        a.update(Update::Sent("chief".into(), Ok("m5 sent to chief".into())));
        a.key(key(KeyCode::F(3)));
        assert!(footer(&a).contains("· e edit ·"), "{}", footer(&a));
    }

    /// An edit of m4 ("also the lints!") in flight, with x typed into the box since.
    fn edit_in_flight() -> App {
        let mut a = with_untaken();
        pick_message(&mut a, "m4");
        a.key(key(KeyCode::Char('e')));
        type_text(&mut a, "!");
        assert_eq!(enter_sends(&mut a).edits.as_deref(), Some("m4"));
        // The edit went with the text: the box is not editing or answering anything, and what is typed is a
        // new draft.
        assert_eq!((editing(&a), picked(&a)), (None, None));
        type_text(&mut a, "x");
        a
    }

    #[test]
    fn an_edit_in_flight_leaves_the_new_draft_alone_when_another_agent_is_shown() {
        for refused in [false, true] {
            let mut a = edit_in_flight();
            a.common.focus = Some("reviewer".into());
            a.switched();
            a.update(Update::Message(
                "reviewer".into(),
                message("m7", "reviewer", "@ada", "done"),
            ));
            pick_message(&mut a, "m7");
            assert_eq!(draft(&a, "chief"), "x");
            if refused {
                a.update(Update::Sent(
                    "chief".into(),
                    Err("m4 has already been taken".into()),
                ));
                assert_eq!(draft(&a, "chief"), "also the lints!x");
                assert_eq!(
                    fault(&a),
                    "chief: m4 has already been taken; Enter sends it as a new one"
                );
            } else {
                a.update(Update::Sent("chief".into(), Ok("m5 sent".into())));
                assert_eq!(draft(&a, "chief"), "x");
            }
            // The answer is about chief's conversation: what is picked in the one shown stays picked.
            assert_eq!(picked(&a), "m7".parse().ok());
        }
    }

    #[test]
    fn an_edit_in_flight_leaves_the_new_draft_alone_on_esc() {
        let mut a = edit_in_flight();
        // Esc leaves the box, a second Esc lets go: there is no edit to drop any more.
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!((picked(&a), draft(&a, "chief")), (None, "x".into()));
        a.update(Update::Sent(
            "chief".into(),
            Err("m4 has already been taken".into()),
        ));
        assert_eq!(draft(&a, "chief"), "also the lints!x");
        assert_eq!(
            fault(&a),
            "m4 has already been taken; Enter sends it as a new one"
        );
    }

    /// A reply "a" to m3 in flight.
    fn reply_in_flight() -> App {
        let mut a = with_untaken();
        pick_message(&mut a, "m3");
        a.key(key(KeyCode::Char('r')));
        type_text(&mut a, "a");
        assert_eq!(enter_sends(&mut a).reply_to.as_deref(), Some("m3"));
        // The reply target went with the text: nothing is picked for the new draft.
        assert_eq!(picked(&a), None);
        a
    }

    #[test]
    fn a_message_picked_again_during_the_flight_is_a_new_pick_the_answer_leaves_alone() {
        let mut a = reply_in_flight();
        a.key(key(KeyCode::Esc));
        a.key(key(KeyCode::Esc));
        pick_message(&mut a, "m3");
        a.key(key(KeyCode::Char('r')));
        type_text(&mut a, "b");
        a.update(Update::Sent("chief".into(), Ok("m5 answers m3".into())));
        assert_eq!(picked(&a), "m3".parse().ok());
        let next = enter_sends(&mut a);
        assert_eq!(
            (next.body.as_str(), next.reply_to.as_deref()),
            ("b", Some("m3"))
        );
    }

    #[test]
    fn a_refused_reply_comes_back_with_its_target_unless_another_is_picked_or_shown() {
        let refuse = |a: &mut App| {
            a.update(Update::Sent("chief".into(), Err("agent is offline".into())));
        };
        // Nothing picked meanwhile: the text is back, and it still answers the same message.
        let mut a = reply_in_flight();
        type_text(&mut a, "b");
        refuse(&mut a);
        assert_eq!(picked(&a), "m3".parse().ok());
        let again = enter_sends(&mut a);
        assert_eq!(
            (again.body.as_str(), again.reply_to.as_deref()),
            ("ab", Some("m3"))
        );

        // Another message picked meanwhile: that pick stays.
        let mut a = reply_in_flight();
        a.key(key(KeyCode::Esc));
        pick_message(&mut a, "m1");
        refuse(&mut a);
        assert_eq!(
            (picked(&a), draft(&a, "chief")),
            ("m1".parse().ok(), "a".into())
        );

        // Another agent shown: nothing of chief's is picked in its conversation.
        let mut a = reply_in_flight();
        a.common.focus = Some("reviewer".into());
        a.switched();
        refuse(&mut a);
        assert_eq!((picked(&a), draft(&a, "chief")), (None, "a".into()));
    }

    #[test]
    fn a_refused_send_comes_back_under_words_being_dictated() {
        let mut a = app(Kind::Talk);
        type_text(&mut a, "ihello");
        enter_sends(&mut a);
        type_text(&mut a, "?");
        a.key(key(KeyCode::Esc));
        assert_eq!(space(&mut a, 0), [Effect::StartDictation(1)]);
        a.update(Update::Sent("chief".into(), Err("agent is offline".into())));
        assert_eq!(draft(&a, "chief"), "hello?");
        a.update(Update::DictationPreview(1, "more".into()));
        assert_eq!(draft(&a, "chief"), "hello? more");
        // Dropping the dictation drops its words only.
        a.key(key(KeyCode::Esc));
        assert_eq!(draft(&a, "chief"), "hello?");
    }

    #[test]
    fn a_picture_read_for_a_draft_no_longer_shown_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        let late = png(&dir, "late.png", 100);
        a.update(Update::Picture("reviewer".into(), Ok(late.clone())));
        assert_eq!(draft(&a, "chief"), "");
        assert_eq!(draft(&a, "reviewer"), "");
        assert!(!late.path.exists());
    }

    #[test]
    fn a_message_lists_the_pictures_that_went_with_it() {
        let mut a = app(Kind::Talk);
        let mut m = message("m1", "@me", "chief", "what is wrong in [Image #1]?");
        m.images = vec![
            atm_core::message::Image {
                number: 1,
                media_type: "image/png".into(),
                bytes: 245_760,
            },
            atm_core::message::Image {
                number: 2,
                media_type: "image/jpeg".into(),
                bytes: 1_258_291,
            },
        ];
        a.update(Update::Message("chief".into(), m));
        a.update(Update::Message(
            "chief".into(),
            message("m2", "chief", "@me", "the title is cut off"),
        ));
        let rows: Vec<String> = screen(&mut a, 60, 40)
            .iter()
            .map(|row| row.trim().to_owned())
            .collect();
        let at = rows.iter().position(|row| row.contains("[Image #1]?"));
        let at = at.expect("the message's text");
        assert_eq!(rows[at + 1], "▎ ▸ Image #1  PNG  240 KB");
        assert_eq!(rows[at + 2], "▎ ▸ Image #2  JPEG  1.2 MB");
        // A message without pictures has no such row.
        assert_eq!(rows.iter().filter(|row| row.contains('▸')).count(), 2);
    }

    #[test]
    fn a_fault_shows_on_the_last_row_while_writing_until_the_next_key() {
        let mut a = app(Kind::Talk);
        a.key(key(KeyCode::Char('i')));
        let none = "no picture on the clipboard";
        a.update(Update::Picture("chief".into(), Err(none.into())));
        assert_eq!(text(&a.footer(80).0), format!("INSERT  {none}"));
        a.key(key(KeyCode::Char('x')));
        assert!(text(&a.footer(80).0).starts_with("INSERT  Enter send"));
        assert_eq!(
            a.common.said, None,
            "cleared, not replaced by a hidden notice"
        );
        // What went well is not shown over the keys while writing: it waits, as before.
        a.update(Update::Said(Ok("m9 sent to chief".into())));
        a.key(key(KeyCode::Char('y')));
        assert!(text(&a.footer(80).0).starts_with("INSERT  Enter send"));
        a.key(key(KeyCode::Esc));
        assert_eq!(footer(&a), "NORMAL  m9 sent to chief");
    }

    #[test]
    fn in_the_vim_box_the_label_goes_in_at_the_cursor_and_ctrl_v_stays_vims_on_its_keys() {
        let Some(mut a) = vim_app() else { return };
        let dir = tempfile::tempdir().unwrap();
        type_text(&mut a, "i");
        a.paste("ab\nxy");
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "gg0l");
        // On Vim's keys Ctrl-V selects a block, as in Vim.
        assert_eq!(a.key(ctrl('v')), Vec::new());
        assert_eq!(box_tag(&a), "VISUAL");
        a.key(key(KeyCode::Esc));
        // On two rows block selection covers just the second column, not the intervening text.
        a.key(ctrl('v'));
        type_text(&mut a, "jd");
        assert_eq!(draft(&a, "chief"), "a\nx");
        type_text(&mut a, "ugg0li"); // Writing again, before the b.

        assert_eq!(a.key(ctrl('v')), vec![Effect::Picture("chief".into())]);
        a.update(Update::Picture(
            "chief".into(),
            Ok(png(&dir, "a.png", 245_760)),
        ));
        assert_eq!(draft(&a, "chief"), "a[Image #1]b\nxy");
        assert!(bottom_edge(&mut a, 70).contains("╰─ Image #1  PNG  240 KB ─"));
        // Vim's undo takes the label out, and with it the picture; redo brings both back.
        a.key(key(KeyCode::Esc));
        type_text(&mut a, "u");
        assert!(!draft(&a, "chief").contains("[Image #1]"));
        assert!(!bottom_edge(&mut a, 70).contains("Image #1"));
        a.key(ctrl('r'));
        assert_eq!(draft(&a, "chief"), "a[Image #1]b\nxy");
        assert!(bottom_edge(&mut a, 70).contains("╰─ Image #1  PNG  240 KB ─"));
    }

    fn search_app() -> App {
        let mut a = app(Kind::Talk);
        statuses(&mut a, |agents| agents[1].unseen = 1); // designer3 needs attention for fallback `n`
        let mut notice = message("m4", "chief", "@me", "Alpha notice should never match");
        notice.notice = true;
        complete_history(
            &mut a,
            vec![
                message("m1", "chief", "@me", "Alpha one at the start"),
                message("m2", "@me", "chief", "unrelated middle"),
                message("m3", "chief", "@me", "second ALPHA match"),
                notice,
                message("m5", "@me", "chief", "alpha three newest [a.b]"),
                message("m6", "chief", "@me", "plain tail"),
            ],
        );
        on_screen(&mut a, 24);
        a
    }

    fn run_search(a: &mut App, query: &str) {
        a.key(key(KeyCode::Char('/')));
        for c in query.chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.key(key(KeyCode::Enter));
    }

    #[test]
    fn slash_opens_search_in_talk_and_jump_elsewhere_while_f_jumps_everywhere() {
        let mut a = search_app();
        a.key(key(KeyCode::Char('/')));
        assert_eq!(footer(&a), "search:");
        a.key(key(KeyCode::Char('a')));
        a.key(key(KeyCode::Char('b')));
        a.key(key(KeyCode::Backspace));
        a.paste("l\npha");
        assert_eq!(footer(&a), "search: al pha");
        // Conversation does not move while typing.
        assert_eq!(picked(&a), None);
        // Esc closes prompt without changing pick or starting a search.
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), None);

        // Start a real search, then Esc and empty Enter inside a second prompt keep it intact.
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m5".parse().ok());
        a.key(key(KeyCode::Char('/')));
        a.key(key(KeyCode::Char('z')));
        a.key(key(KeyCode::Esc));
        assert_eq!(picked(&a), "m5".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /alpha · n older · N newer · Esc ends");
        a.key(key(KeyCode::Char('/')));
        a.key(key(KeyCode::Enter));
        assert_eq!(picked(&a), "m5".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /alpha · n older · N newer · Esc ends");

        // `/` still jumps to an agent in Agents, Profile and Trace.
        for kind in [Kind::Agents, Kind::Profile, Kind::Trace] {
            let mut other = app(kind);
            other.key(key(KeyCode::Char('/')));
            for c in "rev".chars() {
                other.key(key(KeyCode::Char(c)));
            }
            assert_eq!(other.common.mode, Mode::Jump("rev".into()), "{kind:?}");
            assert_eq!(
                other.key(key(KeyCode::Enter)),
                [Effect::Focus("reviewer".into())],
                "{kind:?}"
            );
        }

        // `f` jumps to an agent in every part, including Talk.
        for kind in [Kind::Agents, Kind::Talk, Kind::Profile, Kind::Trace] {
            let mut part = app(kind);
            part.key(key(KeyCode::Char('f')));
            for c in "rev".chars() {
                part.key(key(KeyCode::Char(c)));
            }
            assert_eq!(part.common.mode, Mode::Jump("rev".into()), "{kind:?}");
            assert_eq!(
                part.key(key(KeyCode::Enter)),
                [Effect::Focus("reviewer".into())],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn slash_from_idle_vim_box_opens_search_and_returns_to_normal_mode() {
        let Some(mut a) = vim_app() else { return };
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "needle older"),
                message("m2", "chief", "@me", "other"),
            ],
        );
        a.key(key(KeyCode::Char('i')));
        a.key(key(KeyCode::Esc));
        assert!(footer(&a).starts_with("NORMAL"));
        assert_eq!(a.cursor_bar(), Some(false));
        a.key(key(KeyCode::Char('/')));
        assert_eq!(footer(&a), "search:");
        for c in "needle".chars() {
            a.key(key(KeyCode::Char(c)));
        }
        a.key(key(KeyCode::Enter));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(picked(&a), "m1".parse().ok());
    }

    #[test]
    fn search_picks_newest_from_end_and_next_older_from_pick_ignoring_case_and_notices() {
        let mut a = search_app();
        // From no pick, newest match (m5) is picked; case does not matter.
        run_search(&mut a, "aLpHa");
        assert_eq!(picked(&a), "m5".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /aLpHa · n older · N newer · Esc ends");
        // Full search footer fits at exact width (45); narrower switches to short form with fitted query.
        assert_eq!(
            text(&a.footer(45).0),
            "NORMAL  /aLpHa · n older · N newer · Esc ends"
        );
        assert_eq!(text(&a.footer(44).0), "NORMAL  /aLpHa · n N · Esc");
        assert_eq!(text(&a.footer(26).0), "NORMAL  /aLpHa · n N · Esc");
        assert_eq!(text(&a.footer(24).0), "NORMAL  /aL… · n N · Esc");
        for w in 0..=50 {
            let shown = text(&a.footer(w).0);
            assert!(
                width(&shown) <= w,
                "search footer width {w}: {shown:?} ({})",
                width(&shown)
            );
        }
        // Search prompt shows "search: " with cursor and fits every narrow width without panicking.
        a.key(key(KeyCode::Char('/')));
        let (line, cursor) = a.footer(40);
        assert_eq!(text(&line), "search: ");
        assert_eq!(cursor, Some(8));
        a.paste("a very long query with 界 wide chars");
        for w in 0..=24 {
            let (line, cursor) = a.footer(w);
            let shown = text(&line);
            assert!(
                width(&shown) <= w,
                "width {w}: {shown:?} ({})",
                width(&shown)
            );
            if w > 0 {
                assert!(usize::from(cursor.unwrap()) < w, "width {w}: {cursor:?}");
            }
        }
        a.key(key(KeyCode::Esc));

        // Searching again while on m5 skips m5 itself and skips notice m4, picking m3.
        run_search(&mut a, "ALPHA");
        assert_eq!(picked(&a), "m3".parse().ok());
        // An off-screen match is scrolled into view when drawn.
        let mut tall = app(Kind::Talk);
        receive(
            &mut tall,
            (1..=30).map(|n| {
                let body = if n == 2 {
                    "early buried treasure"
                } else {
                    "filler line"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            }),
        );
        let before = screen(&mut tall, 60, 16);
        let m2: MessageId = "m2".parse().unwrap();
        assert!(!before.iter().any(|r| r.contains("early buried treasure")));
        assert!(!recorded_on_screen(&tall, m2));
        run_search(&mut tall, "treasure");
        assert_eq!(picked(&tall), Some(m2));
        let terminal = drawn(&mut tall, 16);
        find(&terminal, "early buried treasure");
        assert!(recorded_on_screen(&tall, m2));
        // Plain text, no regex: `[a.b]` matches m5 literally, not `aXb`.
        a.key(key(KeyCode::Esc));
        run_search(&mut a, "[a.b]");
        assert_eq!(picked(&a), "m5".parse().ok());
        // No older match from a picked message: keeps pick and says `no older match`.
        run_search(&mut a, "absent");
        assert_eq!(picked(&a), "m5".parse().ok());
        assert_eq!(footer(&a), "NORMAL  no older match");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(footer(&a), "NORMAL  no older match");
        // No match when nothing is picked: says `no match for 'X'`.
        a.key(key(KeyCode::Esc));
        run_search(&mut a, "absent");
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
    }

    #[test]
    fn n_and_shift_n_step_across_three_matches_with_counts_and_report_ends() {
        let mut a = search_app();
        // With no search on, `n` still goes to the agent that needs you.
        assert_eq!(
            a.key(key(KeyCode::Char('n'))),
            [Effect::Focus("designer3".into())]
        );

        // Start search: newest match m5, then n -> m3 -> m1 -> end; N -> m3 -> m5 -> end.
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m5".parse().ok());
        assert!(a.key(key(KeyCode::Char('n'))).is_empty());
        assert_eq!(picked(&a), "m3".parse().ok());
        assert!(a.key(key(KeyCode::Char('n'))).is_empty());
        assert_eq!(picked(&a), "m1".parse().ok());
        assert!(a.key(key(KeyCode::Char('n'))).is_empty());
        assert_eq!(picked(&a), "m1".parse().ok());
        assert_eq!(footer(&a), "NORMAL  no older match");

        assert!(a.key(key(KeyCode::Char('N'))).is_empty());
        assert_eq!(picked(&a), "m3".parse().ok());
        assert!(a.key(key(KeyCode::Char('N'))).is_empty());
        assert_eq!(picked(&a), "m5".parse().ok());
        assert!(a.key(key(KeyCode::Char('N'))).is_empty());
        assert_eq!(picked(&a), "m5".parse().ok());
        assert_eq!(footer(&a), "NORMAL  no newer match");

        // Counts repeat n and N.
        a.key(key(KeyCode::Char('2')));
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m1".parse().ok());
        a.key(key(KeyCode::Char('2')));
        a.key(key(KeyCode::Char('N')));
        assert_eq!(picked(&a), "m5".parse().ok());
        // 3n runs out after 2 matches, stays on m1 and reports end.
        a.key(key(KeyCode::Char('3')));
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m1".parse().ok());
        assert_eq!(footer(&a), "NORMAL  no older match");

        // Manual moves, y and G keep the search on.
        assert_eq!(
            a.key(key(KeyCode::Char('y'))),
            [Effect::Copy("Alpha one at the start".into())]
        );
        a.key(key(KeyCode::Char('j'))); // moves to m2
        assert_eq!(picked(&a), "m2".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /alpha · n older · N newer · Esc ends");
        a.key(key(KeyCode::Char('N'))); // next newer from m2 is m3
        assert_eq!(picked(&a), "m3".parse().ok());

        // G clears pick while keeping search on: N reports no newer match, n starts from end (m5).
        a.key(key(KeyCode::Char('G')));
        assert_eq!(picked(&a), None);
        a.key(key(KeyCode::Char('N')));
        assert_eq!(footer(&a), "NORMAL  no newer match");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m5".parse().ok());
    }

    #[test]
    fn search_ends_on_esc_writing_dictation_and_agent_switch_restoring_n() {
        let needs_you = [Effect::Focus("designer3".into())];

        // 1. Esc in Normal mode ends search and clears pick in one press.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m5".parse().ok());
        a.key(key(KeyCode::Esc));
        assert_eq!(picked(&a), None);
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 2. `i` ends search.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        a.key(key(KeyCode::Char('i')));
        a.key(key(KeyCode::Esc));
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 3. Enter in Normal mode ends search.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        a.key(key(KeyCode::Enter));
        a.key(key(KeyCode::Esc));
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 4. `r` ends search while keeping the reply target.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        a.key(key(KeyCode::Char('r')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(picked(&a), "m5".parse().ok());
        a.key(key(KeyCode::Esc));
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 5. `e` on an untaken own message ends search while keeping the edit target.
        let mut a = search_app();
        set_untaken(&mut a, &["m5"]);
        run_search(&mut a, "alpha");
        a.key(key(KeyCode::Char('e')));
        assert_eq!(a.common.mode, Mode::Insert);
        assert_eq!(editing(&a), "m5".parse().ok());
        a.key(key(KeyCode::Esc));
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 6. Click in the draft box ends search.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        let terminal = drawn(&mut a, 24);
        let box_at = find(&terminal, "i to write");
        click(&mut a, box_at);
        assert_eq!(a.common.mode, Mode::Insert);
        a.key(key(KeyCode::Esc));
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 7. Dictation ends search.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        assert_eq!(
            a.key_at(key(KeyCode::Char(' ')), 1_000),
            [Effect::StartDictation(1)]
        );
        a.key_at(key(KeyCode::Esc), 1_100);
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 8. Switching to another agent ends both an active search and an open search prompt.
        let mut a = search_app();
        run_search(&mut a, "alpha");
        a.key(key(KeyCode::Char('/')));
        a.key(key(KeyCode::Char('x')));
        a.switched();
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(a.key(key(KeyCode::Char('n'))), needs_you);

        // 9. Outside tmux, search works locally in the talk part.
        let mut a = App::new(Kind::Talk, Some("chief".into()), false);
        a.test_box(None);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "alpha first"),
                message("m2", "chief", "@me", "alpha second"),
            ],
        );
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m2".parse().ok());
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m1".parse().ok());
    }

    #[test]
    fn search_uses_live_messages_on_arrival_and_edit() {
        let mut a = search_app();
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m5".parse().ok());

        // New matching message arrives: pick does not move, N reaches it.
        a.update(Update::Message(
            "chief".into(),
            message("m7", "chief", "@me", "fresh ALPHA arrival"),
        ));
        assert_eq!(picked(&a), "m5".parse().ok());
        a.key(key(KeyCode::Char('N')));
        assert_eq!(picked(&a), "m7".parse().ok());

        // Picked message replaced by a non-matching edit: pick goes, search stays on, n starts from end.
        let mut edited = message("m8", "chief", "@me", "rewritten without keyword");
        edited.edits = "m7".parse().ok();
        a.update(Update::Message("chief".into(), edited));
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  /alpha · n older · N newer · Esc ends");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m5".parse().ok());
    }

    #[test]
    fn help_table_describes_slash_n_and_f_per_part() {
        let talk_help: Vec<String> = help_rows(Kind::Talk);
        assert!(
            talk_help
                .iter()
                .any(|row| row.starts_with("/ ") && row.contains("search")),
            "{talk_help:?}"
        );
        assert!(
            talk_help
                .iter()
                .any(|row| row.starts_with("f ") && row.contains("jump")),
            "{talk_help:?}"
        );
        assert!(
            talk_help.iter().any(|row| row.starts_with("n N")
                && row.contains("match")
                && row.contains("agent")),
            "{talk_help:?}"
        );
        for kind in [Kind::Agents, Kind::Profile, Kind::Trace] {
            let rows: Vec<String> = help_rows(kind);
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("jump to an agent"))
                    .count(),
                1,
                "{kind:?}: {rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|row| row == "f /        jump to an agent by name"),
                "{kind:?}: {rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|row| row == "n N        next / previous agent that needs you"),
                "{kind:?}: {rows:?}"
            );
            assert!(
                !rows
                    .iter()
                    .any(|row| row.starts_with("n N") && row.contains("match")),
                "{kind:?}: {rows:?}"
            );
        }
    }

    #[test]
    fn jump_prompt_uses_agent_label_in_every_part() {
        for kind in [Kind::Agents, Kind::Talk, Kind::Profile, Kind::Trace] {
            let mut a = app(kind);
            a.key(key(KeyCode::Char('f')));
            let (line, cursor) = a.footer(31);
            assert_eq!(text(&line), "agent:    → chief", "{kind:?}");
            assert_eq!(cursor, Some(7), "{kind:?}");
            a.key(key(KeyCode::Char('r')));
            a.key(key(KeyCode::Char('e')));
            a.key(key(KeyCode::Char('v')));
            let (line, cursor) = a.footer(31);
            assert_eq!(text(&line), "agent: rev   → reviewer", "{kind:?}");
            assert_eq!(cursor, Some(10), "{kind:?}");
            for w in 0..=24 {
                let (line, cursor) = a.footer(w);
                assert!(width(&text(&line)) <= w, "{kind:?} width {w}");
                if w > 0 {
                    assert!(usize::from(cursor.unwrap()) < w, "{kind:?} width {w}");
                }
            }
        }
    }

    #[test]
    fn editing_in_normal_mode_refuses_search_until_finished_or_escaped() {
        let mut a = search_app();
        set_untaken(&mut a, &["m5"]);
        let frame = drawn(&mut a, 35);
        click(&mut a, find(&frame, "m5"));
        a.key(key(KeyCode::Char('e')));
        a.key(key(KeyCode::Esc));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(editing(&a), "m5".parse().ok());
        a.key(key(KeyCode::Char('/')));
        assert_eq!(a.common.mode, Mode::Normal);
        assert_eq!(footer(&a), "NORMAL  finish or Esc the edit first");
        assert_eq!(picked(&a), "m5".parse().ok());
    }

    fn feed_history(a: &mut App, agent: &str, last: usize, msgs: &[Message]) {
        a.update(Update::Reset(Stream::History(agent.into(), last)));
        let skip = msgs.len().saturating_sub(last);
        for m in msgs.iter().skip(skip) {
            a.update(Update::Message(agent.into(), m.clone()));
        }
    }

    #[test]
    fn search_loads_earlier_messages_by_doubling_until_a_match_is_picked() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = match n {
                    20 => "oldest needle match",
                    80 => "closer needle match",
                    _ => "ordinary message",
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        assert_eq!(text(&a.footer(33).0), "NORMAL  searching older…");
        assert_eq!(picked(&a), None);

        // A late message from the previous stream arriving before Reset(400) must not close the 400 batch.
        let m501 = message("m501", "chief", "@me", "late arrival");
        store.push(m501.clone());
        a.update(Update::Message("chief".into(), m501));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // First doubled page (400): m102..=m501 has no match, count == 400, so it doubles again to 800.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        assert_eq!(picked(&a), None);

        // Second doubled page (800): stream sends oldest first; wait for batch completion so nearest match (m80) wins.
        a.update(Update::Reset(Stream::History("chief".into(), 4 * PAGE)));
        for m in store.iter().take(500) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  searching older…");
        a.update(Update::Message("chief".into(), store[500].clone()));
        assert_eq!(picked(&a), "m80".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");

        // Next n steps to m20; one more n confirms nothing older than m1 exists (1600), then stops asking.
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m20".parse().ok());
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 8 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 8 * PAGE, &store);
        assert_eq!(picked(&a), "m20".parse().ok());
        assert_eq!(footer(&a), "NORMAL  no older match");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(footer(&a), "NORMAL  no older match");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 8 * PAGE)));
    }

    #[test]
    fn search_stops_at_start_for_exact_200_message_conversation() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=PAGE)
            .map(|n| message(&format!("m{n}"), "chief", "@me", "plain line"))
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "absent");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // Replay returns all 200 messages (< 400 asked): start of conversation is loaded.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        assert_eq!(picked(&a), None);

        // Another n makes no further request.
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
    }

    #[test]
    fn search_counts_withdrawn_messages_in_first_page_and_loads_earlier_match() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=250)
            .map(|n| {
                let body = if n == 30 { "buried needle" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        store[199].withdrawn = true;
        store[200].edits = "m200".parse().ok();
        feed_history(&mut a, "chief", PAGE, &store);
        assert_eq!(headers(&mut a).len(), PAGE - 1);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(picked(&a), "m30".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn any_key_while_looking_stops_looking_keeps_loaded_messages_and_acts_normally() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if n == 110 { "needle here" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);
        on_screen(&mut a, 24);

        run_search(&mut a, "needle");
        assert_eq!(footer(&a), "NORMAL  searching older…");
        // Stream starts sending the 400 page; first 50 messages arrive.
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().skip(100).take(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(headers(&mut a).len(), PAGE + 50);

        // Pressing `k` stops looking, acts as `k` normally does, and keeps what was loaded.
        a.key(key(KeyCode::Char('k')));
        assert_eq!(picked(&a), "m500".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
        assert_eq!(headers(&mut a).len(), PAGE + 50);
        // Finishing the in-flight batch must not jump to m110 or double to 800.
        for m in store.iter().skip(150) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(picked(&a), "m500".parse().ok());
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // Esc while looking stops looking, ends search and clears pick, keeping loaded messages.
        a.key(key(KeyCode::Char('n'))); // picks m110 now that it's loaded
        assert_eq!(picked(&a), "m110".parse().ok());
        a.key(key(KeyCode::Char('n'))); // asks for 800
        assert_eq!(footer(&a), "NORMAL  searching older…");
        a.key(key(KeyCode::Esc));
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  j k pick a message · ? keys");
        assert_eq!(headers(&mut a).len(), 2 * PAGE);
    }

    #[test]
    fn agent_switch_and_lost_connection_stop_looking_earlier() {
        let store: Vec<Message> = (1..=300)
            .map(|n| message(&format!("m{n}"), "chief", "@me", "ordinary"))
            .collect();

        // Agent switch ends both looking and search.
        let mut a = app(Kind::Talk);
        statuses(&mut a, |agents| agents[1].unseen = 1);
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "absent");
        assert_eq!(footer(&a), "NORMAL  searching older…");
        a.switched();
        assert_eq!(
            a.key(key(KeyCode::Char('n'))),
            [Effect::Focus("designer3".into())]
        );

        // Lost connection stops looking and shows the existing lost-connection notice.
        let mut a = app(Kind::Talk);
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "absent");
        assert_eq!(footer(&a), "NORMAL  searching older…");
        a.update(Update::Lost("atmd closed".into()));
        assert_eq!(footer(&a), "atmd closed; retrying");
        // Reconnect does not resume looking on its own.
        a.update(Update::Status(atm_protocol::StatusLine {
            agents: a.common.agents.clone(),
            ..Default::default()
        }));
        assert_eq!(footer(&a), "NORMAL  /absent · n older · N newer · Esc ends");
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  /absent · n older · N newer · Esc ends");
    }

    #[test]
    fn conversation_of_five_asks_once_for_400_on_search_or_scroll_then_reaches_start() {
        let store: Vec<Message> = (1..=5)
            .map(|n| message(&format!("m{n}"), "chief", "@me", &format!("short {n}")))
            .collect();

        // First search asks once for 400; nothing older comes -> start_reached -> no further request.
        let mut a = app(Kind::Talk);
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "absent");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // First g to the top asks once for 400; nothing older comes -> start_reached -> no further request.
        let mut b = app(Kind::Talk);
        feed_history(&mut b, "chief", PAGE, &store);
        on_screen(&mut b, 8);
        b.key(key(KeyCode::Char('g')));
        on_screen(&mut b, 8);
        assert!(screen(&mut b, 80, 8).last().unwrap().contains("more below"));
        assert!(b
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        feed_history(&mut b, "chief", 2 * PAGE, &store);
        b.key(key(KeyCode::Char('g')));
        on_screen(&mut b, 8);
        assert!(b
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
    }

    #[test]
    fn search_count_prefix_continues_across_earlier_pages() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = match n {
                    50 | 150 | 450 => "needle match",
                    _ => "ordinary",
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);
        // Start search (picks m450), then 2n needs m150 (in page 2) and m50 (in page 3).
        run_search(&mut a, "needle");
        assert_eq!(picked(&a), "m450".parse().ok());
        a.key(key(KeyCode::Char('2')));
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        // m150 picked (1 step left), so it automatically doubles to 800 for the 2nd step.
        assert_eq!(picked(&a), "m150".parse().ok());
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m50".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    fn cell_modifiers(
        terminal: &ratatui::Terminal<ratatui::backend::TestBackend>,
        text: &str,
    ) -> Vec<Modifier> {
        let (x, y) = find(terminal, text);
        let buf = terminal.backend().buffer();
        (0..text.chars().count())
            .map(|i| buf[(x + i as u16, y)].modifier)
            .collect()
    }

    #[test]
    fn search_marks_matches_in_picked_message_with_reverse_video_only() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", "unpicked alpha here"),
                message("m2", "chief", "@me", "Say **Al**pha and ALPHA here"),
            ],
        );
        on_screen(&mut a, 24);
        run_search(&mut a, "alpha");
        assert_eq!(picked(&a), "m2".parse().ok());

        let terminal = drawn(&mut a, 24);
        // Both matches in the picked message (including across bold span) are reversed, keeping original styles.
        let first_mods = cell_modifiers(&terminal, "Alpha");
        assert!(first_mods.iter().all(|m| m.contains(Modifier::REVERSED)));
        assert!(first_mods[0].contains(Modifier::BOLD));
        assert!(first_mods[1].contains(Modifier::BOLD));
        assert!(!first_mods[2].contains(Modifier::BOLD));
        assert!(cell_modifiers(&terminal, "ALPHA")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
        // Terminal's own colours only: no fg/bg colour added onto plain text match.
        let (x, y) = find(&terminal, "ALPHA");
        let cell = &terminal.backend().buffer()[(x, y)];
        assert_eq!(cell.fg, ratatui::style::Color::Reset);
        assert_eq!(cell.bg, ratatui::style::Color::Reset);
        // Surrounding text in m2 and the match in unpicked m1 are NOT reversed.
        assert!(cell_modifiers(&terminal, "Say ")
            .iter()
            .all(|m| !m.contains(Modifier::REVERSED)));
        assert!(cell_modifiers(&terminal, "unpicked alpha")
            .iter()
            .all(|m| !m.contains(Modifier::REVERSED)));

        // Esc ends search and clears the reverse-video mark.
        a.key(key(KeyCode::Esc));
        let terminal = drawn(&mut a, 24);
        assert!(cell_modifiers(&terminal, "Alpha")
            .iter()
            .all(|m| !m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn search_marks_match_wrapped_across_two_rows() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [message(
                "m1",
                "chief",
                "@me",
                "prefix padding words needle phrase trailing",
            )],
        );
        run_search(&mut a, "needle phrase");
        let backend = ratatui::backend::TestBackend::new(34, 16);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::chat::app::draw(&mut a, frame))
            .unwrap();
        let (_, y1) = find(&terminal, "needle");
        let (_, y2) = find(&terminal, "phrase");
        assert_eq!(y2, y1 + 1, "expected match to wrap across two rows");
        assert!(cell_modifiers(&terminal, "needle")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
        assert!(cell_modifiers(&terminal, "phrase")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn search_scrolls_tall_picked_message_to_first_match() {
        let mut lines = vec!["TOP_OF_TALL_MESSAGE".to_owned()];
        for n in 2..=34 {
            lines.push(format!("filler line {n}"));
        }
        lines.push("DEEP_NEEDLE_ROW right here".to_owned());
        lines.push("bottom line of tall message".to_owned());
        let tall_body = lines.join("\n");

        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [
                message("m1", "chief", "@me", &tall_body),
                message("m2", "chief", "@me", "short tail"),
            ],
        );
        on_screen(&mut a, 16);

        // Tall message with rendered match: scrolls so the match row is in view, not the message's top.
        run_search(&mut a, "deep_needle_row");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "DEEP_NEEDLE_ROW")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
        let buf_text: String = (0..16)
            .map(|y| {
                (0..60)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!buf_text.contains("TOP_OF_TALL_MESSAGE"));
    }

    const FORMULA_BODY: &str = r"\[\begin{aligned}
x^\top S x &= (c_1 q_1 + c_2 q_2)^\top S (c_1 q_1 + c_2 q_2) \\
           &= \lambda_1 c_1^2 + \lambda_2 c_2^2
\end{aligned}\]";

    #[test]
    fn search_matches_and_marks_phrase_across_inline_code() {
        let mut a = app(Kind::Talk);
        receive(
            &mut a,
            [message("m1", "chief", "@me", "run `cargo test` now")],
        );
        run_search(&mut a, "run cargo test");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "run cargo test")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn search_matches_and_marks_phrase_across_bold() {
        let mut a = app(Kind::Talk);
        receive(&mut a, [message("m1", "chief", "@me", "**bold** word")]);
        run_search(&mut a, "bold word");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        let mods = cell_modifiers(&terminal, "bold word");
        assert!(mods.iter().all(|m| m.contains(Modifier::REVERSED)));
        assert!(mods[0].contains(Modifier::BOLD));
        assert!(!mods[5].contains(Modifier::BOLD));
    }

    #[test]
    fn search_matches_and_marks_rendered_formula() {
        let mut a = app(Kind::Talk);
        receive(&mut a, [message("m1", "chief", "@me", FORMULA_BODY)]);
        run_search(&mut a, "λ₁c");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "λ₁c")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn search_does_not_match_hidden_formula_source() {
        let mut a = app(Kind::Talk);
        complete_history(&mut a, vec![message("m1", "chief", "@me", FORMULA_BODY)]);
        run_search(&mut a, "lambda");
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  no match for 'lambda'");
    }

    #[test]
    fn search_does_not_match_hidden_link_address() {
        let mut a = app(Kind::Talk);
        complete_history(
            &mut a,
            vec![message(
                "m1",
                "chief",
                "@me",
                "Read [click label](https://secret-target.example) now",
            )],
        );
        run_search(&mut a, "secret-target");
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  no match for 'secret-target'");
        // The shown link text itself still matches and is marked.
        run_search(&mut a, "click label");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "click label")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn search_skips_notice_and_matches_plain_text_and_final_greek_sigma() {
        let mut a = app(Kind::Talk);
        let mut notice = message("m1", "chief", "@me", "system notice marker");
        notice.notice = true;
        complete_history(
            &mut a,
            vec![
                notice,
                message("m2", "chief", "@me", "Plain Word and ΟΔΥΣΣΕΥΣ here"),
            ],
        );

        // Notice text is never matched.
        run_search(&mut a, "notice marker");
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  no match for 'notice marker'");

        // Plain message matches case-insensitively and is marked.
        run_search(&mut a, "PLAIN word");
        assert_eq!(picked(&a), "m2".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "Plain Word")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));

        // Final Greek sigma folds identically in search and mark (both per-char lowercase).
        a.key(key(KeyCode::Esc));
        run_search(&mut a, "ΟΔΥΣΣΕΥΣ");
        assert_eq!(picked(&a), "m2".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "ΟΔΥΣΣΕΥΣ")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn scroll_to_top_loads_earlier_messages_when_first_page_contains_a_withdrawn_edit() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=250)
            .map(|n| message(&format!("m{n}"), "chief", "@me", &format!("Item #{n}")))
            .collect();
        store[248].withdrawn = true;
        store[249].edits = "m249".parse().ok();
        feed_history(&mut a, "chief", PAGE, &store);
        assert_eq!(headers(&mut a).len(), PAGE - 1);

        on_screen(&mut a, 12);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // Earlier messages arrive; message 1 is now loaded. One confirmation scroll reaches start, then stops.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(headers(&mut a).first().map(String::as_str), Some("m1"));
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 3 * PAGE)));
        feed_history(&mut a, "chief", 3 * PAGE, &store);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 3 * PAGE)));
    }

    #[test]
    fn scroll_to_top_with_exact_200_messages_asks_once_then_knows_start_is_loaded() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=PAGE)
            .map(|n| message(&format!("m{n}"), "chief", "@me", &format!("line {n}")))
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        // At the top it asks once for the next page (400), and does not ask again while waiting.
        on_screen(&mut a, 12);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // Replay returns 200 (< 400): scrolling to the top again or searching makes no further request.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        run_search(&mut a, "absent");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
    }

    #[test]
    fn exact_400_message_conversation_stops_after_reloading_to_800() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=2 * PAGE)
            .map(|n| message(&format!("m{n}"), "chief", "@me", &format!("row {n}")))
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        // Search asks for 400; brings m1..=m200 (older), so it doubles to 800 to confirm start.
        run_search(&mut a, "absent");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // 800 brings nothing older than m1 -> start_reached -> no match, no further request.
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
    }

    #[test]
    fn reload_restarted_by_second_reset_still_closes_cleanly() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=350)
            .map(|n| {
                let body = if n == 150 { "needle hit" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        // First Reset(400) delivers m1..=m50, then the stream restarts with a second Reset(400).
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().take(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in &store {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(picked(&a), "m150".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
        // A full 400-row replay could ask again even after falsely concluding it was at the start.
        a.key(key(KeyCode::Char('n')));
        assert_eq!(history_limit(&a), 4 * PAGE);
    }

    #[test]
    fn shift_n_during_in_flight_reload_does_nothing() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=400)
            .map(|n| {
                let body = if matches!(n, 150 | 350 | 390) {
                    "needle hit"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "needle");
        assert_eq!(picked(&a), "m390".parse().ok());
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m350".parse().ok());

        // Start a 400 reload via scrolling, receive partial backlog.
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().take(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }

        // Pressing N during reload must do nothing (keep m350, no error, not looking).
        a.key(key(KeyCode::Char('N')));
        assert_eq!(picked(&a), "m350".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");

        // Once the reload completes, N steps normally to m390.
        for m in store.iter().skip(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        a.key(key(KeyCode::Char('N')));
        assert_eq!(picked(&a), "m390".parse().ok());
    }

    #[test]
    fn replay_jumping_past_held_messages_and_withdrawn_first_message_handled_safely() {
        // A replay that jumps past the newest held message closes reload without setting start_reached.
        let mut a = app(Kind::Talk);
        let held: Vec<Message> = (1..=5)
            .map(|n| message(&format!("m{n}"), "chief", "@me", "old"))
            .collect();
        feed_history(&mut a, "chief", PAGE, &held);
        run_search(&mut a, "absent");
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        a.update(Update::Message(
            "chief".into(),
            message("m500", "chief", "@me", "far newer"),
        ));
        assert_eq!(history_limit(&a), 4 * PAGE);

        // Editing message #1 leaves a withdrawn m1 before kept m2..=m5; reload still reaches start cleanly.
        let mut b = app(Kind::Talk);
        let mut edited_start: Vec<Message> = (1..=5)
            .map(|n| message(&format!("m{n}"), "chief", "@me", "plain"))
            .collect();
        edited_start[0].withdrawn = true;
        edited_start[1].edits = "m1".parse().ok();
        feed_history(&mut b, "chief", PAGE, &edited_start);
        run_search(&mut b, "absent");
        assert!(b
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        feed_history(&mut b, "chief", 2 * PAGE, &edited_start);
        assert_eq!(footer(&b), "NORMAL  no match for 'absent'");
    }

    #[test]
    fn case1_reload_doubles_when_newer_message_follows_anchor() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if n == 50 { "buried needle" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // m501 is stored before select(400), so replay is m102..=m501.
        // At m500 (only 399 messages in), older messages arrived, so search doubles to 800 right away.
        store.push(message("m501", "chief", "@me", "arrived during restart"));
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().skip(101).take(2 * PAGE - 1) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // Trailing m501 arrives before Reset(800), then the 800 replay completes and picks m50.
        a.update(Update::Message("chief".into(), store[500].clone()));
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m50".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn case2_n_waits_for_in_flight_reload_instead_of_scanning_partial_hole() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=400)
            .map(|n| {
                let body = if matches!(n, 10 | 190 | 350) {
                    "needle hit"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "needle");
        assert_eq!(picked(&a), "m350".parse().ok());

        // Start a 400 reload via scrolling, receive Reset(400) and only m1..=m50 (leaving a hole m51..=m200).
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().take(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }

        // Pressing n while the reload has a hole must wait, NOT pick m10 and skip m190.
        a.key(key(KeyCode::Char('n')));
        assert_eq!(picked(&a), "m350".parse().ok());
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // Finish the reload: m190 arrives and is picked.
        for m in store.iter().skip(50) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(picked(&a), "m190".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn case3_search_resumes_by_number_when_pick_is_edited_during_wait() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=400)
            .map(|n| {
                let body = if matches!(n, 190 | 350) {
                    "needle hit"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);
        run_search(&mut a, "needle");
        assert_eq!(picked(&a), "m350".parse().ok());

        // Step older from m350 -> asks for 400.
        a.key(key(KeyCode::Char('n')));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // During the wait, m350 is replaced by edit m401 (which still matches), clearing the pick.
        let mut edit = message("m401", "chief", "@me", "needle hit edited");
        edit.edits = "m350".parse().ok();
        store[349].withdrawn = true;
        store.push(edit.clone());
        a.update(Update::Message("chief".into(), edit));
        assert_eq!(picked(&a), None);

        // Reload completes: search resumes before 350 and picks m190, NOT m401.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(picked(&a), "m190".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn case4_status_lost_after_reset_does_not_stall_completed_reload() {
        let mut a = app(Kind::Talk);
        let store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if n == 50 { "needle hit" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert_eq!(footer(&a), "NORMAL  searching older…");
        // History socket delivers Reset(400), then status socket drops.
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        a.update(Update::Lost("atmd closed".into()));
        // History stream (its own socket) finishes the 400 backlog while status is down.
        for m in store.iter().skip(100) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        // Status returns; pressing n doubles to 800 instead of waiting for a Reset(400) that never comes.
        a.update(Update::Status(atm_protocol::StatusLine {
            agents: a.common.agents.clone(),
            ..Default::default()
        }));
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m50".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn case5a_marks_fold_final_greek_sigma_on_both_sides() {
        // Greek capitals ΟΣ found and marked by final-sigma query ος.
        let mut a = app(Kind::Talk);
        receive(&mut a, [message("m1", "chief", "@me", "Say ΟΣ here")]);
        run_search(&mut a, "ος");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn(&mut a, 16);
        assert!(cell_modifiers(&terminal, "ΟΣ")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));
    }

    #[test]
    fn case5b_marks_keep_combining_marks_in_one_cluster_span() {
        // Combining acute accent on Cafe + U+0301 stays attached to 'e' and is marked when searching "cafe".
        let mut b = app(Kind::Talk);
        receive(
            &mut b,
            [message("m1", "chief", "@me", "Visit Cafe\u{0301} now")],
        );
        run_search(&mut b, "cafe");
        assert_eq!(picked(&b), "m1".parse().ok());
        let terminal = drawn(&mut b, 16);
        let (x, y) = find(&terminal, "Caf");
        let buf = terminal.backend().buffer();
        let e_cell = &buf[(x + 3, y)];
        assert_eq!(
            e_cell.symbol(),
            "e\u{0301}",
            "combining accent must not vanish from cell"
        );
        assert!(e_cell.modifier.contains(Modifier::REVERSED));
        for dx in 0..=3 {
            assert!(buf[(x + dx, y)].modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn full_snapshot_after_clean_close_heals_wrong_start_reached() {
        // Held m301..=m500; m501..=m700 are stored before select(400), so replay is m301..=m700.
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if matches!(n, 50 | 450) {
                    "buried needle"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        // Search picks m450, then n asks for 400 (held m301..=m500).
        run_search(&mut a, "needle");
        assert_eq!(picked(&a), "m450".parse().ok());
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // 200 new messages arrive in the daemon before snapshot(400) runs, so replay is m301..=m700.
        for n in 501..=700 {
            store.push(message(&format!("m{n}"), "chief", "@me", "new arrival"));
        }
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().skip(300).take(PAGE) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        // At m500 nothing older than m301 arrived and closing number == 500, so it says "no older match" once.
        a.key(key(KeyCode::Char('n')));
        assert_eq!(history_limit(&a), 2 * PAGE);
        assert_eq!(footer(&a), "NORMAL  no older match");

        // As the rest of the 400-message snapshot (m501..=m700) arrives, count reaches 400 and may_have_earlier heals.
        for m in store.iter().skip(500) {
            a.update(Update::Message("chief".into(), m.clone()));
        }

        // Next n doubles to 800 and finds m50.
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m50".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn old_stream_message_right_after_reset_does_not_set_start_reached_and_finds_match() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if n == 150 {
                    "buried needle"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // Reset(400) arrives, then m501 from the old stream arrives before the replay m102..=m501.
        let m501 = message("m501", "chief", "@me", "late from old stream");
        store.push(m501.clone());
        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        a.update(Update::Message("chief".into(), m501));
        // Early close at 501 != 500 must NOT set start_reached; search doubles to 800 instead.
        assert_eq!(history_limit(&a), 4 * PAGE);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // Replay m102..=m501 from the 400 stream arrives (ignored for closing 800), then 800 completes on m150.
        for m in store.iter().skip(101) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        assert_eq!(history_limit(&a), 4 * PAGE);
        assert_eq!(footer(&a), "NORMAL  searching older…");
        assert_eq!(picked(&a), None);
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m150".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn short_conversation_heals_after_full_window_of_live_messages_and_reconfirms_start() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=5)
            .map(|n| message(&format!("m{n}"), "chief", "@me", "early"))
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        // One empty request (400) sets start_reached.
        run_search(&mut a, "absent");
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(history_limit(&a), 2 * PAGE);

        // 394 live messages later (399 total on this stream < 400): still start_reached.
        for n in 6..=399 {
            let m = message(&format!("m{n}"), "chief", "@me", "live");
            store.push(m.clone());
            a.update(Update::Message("chief".into(), m));
        }
        a.key(key(KeyCode::Char('n')));
        assert_eq!(history_limit(&a), 2 * PAGE);

        // The 395th live message brings stream_received to 400 == last(): may_have_earlier is true again.
        let m400 = message("m400", "chief", "@me", "live");
        store.push(m400.clone());
        a.update(Update::Message("chief".into(), m400));

        // One request (800) brings nothing older and sets start_reached again.
        a.key(key(KeyCode::Char('n')));
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
        a.key(key(KeyCode::Char('n')));
        assert_eq!(history_limit(&a), 4 * PAGE);
        assert_eq!(footer(&a), "NORMAL  no match for 'absent'");
    }

    #[test]
    fn reload_page_of_withdrawn_rows_keeps_may_have_earlier_and_finds_older_match() {
        // Held m301..=m500; reload for 400 whose rows m101..=m300 are all withdrawn; match at m50.
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if n == 50 { "buried needle" } else { "ordinary" };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        for m in store.iter_mut().skip(100).take(PAGE) {
            m.withdrawn = true;
        }
        feed_history(&mut a, "chief", PAGE, &store);

        run_search(&mut a, "needle");
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));

        // Reload 400 brings 200 withdrawn rows (m101..=m300) + 200 held rows (m301..=m500): count reaches 400,
        // so may_have_earlier() stays true and the waiting search immediately doubles to 800 and brings m50.
        feed_history(&mut a, "chief", 2 * PAGE, &store);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 4 * PAGE)));
        assert_eq!(footer(&a), "NORMAL  searching older…");

        feed_history(&mut a, "chief", 4 * PAGE, &store);
        assert_eq!(picked(&a), "m50".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");
    }

    #[test]
    fn withdrawn_row_during_reload_evicts_held_match_before_search_resumes() {
        let mut a = app(Kind::Talk);
        let mut store: Vec<Message> = (1..=500)
            .map(|n| {
                let body = if matches!(n, 150 | 450) {
                    "needle hit"
                } else {
                    "ordinary"
                };
                message(&format!("m{n}"), "chief", "@me", body)
            })
            .collect();
        feed_history(&mut a, "chief", PAGE, &store);

        // Start a 400 reload via scrolling, then run search while the reload is in flight.
        on_screen(&mut a, 12);
        a.key(key(KeyCode::Char('g')));
        on_screen(&mut a, 12);
        assert!(a
            .streams()
            .contains(&Stream::History("chief".into(), 2 * PAGE)));
        run_search(&mut a, "needle");
        assert_eq!(footer(&a), "NORMAL  searching older…");

        // While the reload restarts, m450 is edited into non-matching m501.
        // The replay brings m450 withdrawn, closes at m500, then brings m501.
        store[449].withdrawn = true;
        let mut edit = message("m501", "chief", "@me", "rewritten without keyword");
        edit.edits = "m450".parse().ok();
        store.push(edit.clone());

        a.update(Update::Reset(Stream::History("chief".into(), 2 * PAGE)));
        for m in store.iter().skip(101).take(2 * PAGE - 1) {
            a.update(Update::Message("chief".into(), m.clone()));
        }
        // At close (m500), stale m450 was already evicted by its withdrawn row, so m150 is picked (never m450).
        assert_eq!(picked(&a), "m150".parse().ok());
        assert_eq!(footer(&a), "NORMAL  /needle · n older · N newer · Esc ends");

        // Trailing non-matching replacement m501 arrives; m150 stays picked.
        a.update(Update::Message("chief".into(), edit));
        assert_eq!(picked(&a), "m150".parse().ok());
        assert!(!headers(&mut a).iter().any(|id| id == "m450"));
    }

    fn drawn_at(
        a: &mut App,
        cols: u16,
        rows: u16,
    ) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let backend = ratatui::backend::TestBackend::new(cols, rows);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::chat::app::draw(a, frame))
            .unwrap();
        terminal
    }

    #[test]
    fn search_finds_and_marks_narrow_one_line_matrix_only_after_draw() {
        let matrix = r"\[\begin{bmatrix}1111111111&2222222222&3333333333\\41&52&63\end{bmatrix}\]";
        let mut a = app(Kind::Talk);
        complete_history(&mut a, vec![message("m1", "chief", "@me", matrix)]);

        // Before any draw, search lays out only at SEARCH_WIDTH (stacked matrix, no semicolon).
        run_search(&mut a, "3333333333;");
        assert_eq!(picked(&a), None);
        assert_eq!(footer(&a), "NORMAL  no match for '3333333333;'");

        // After drawing at 33 columns, the matrix falls back to its one-line form with `;` and matches + marks.
        let _ = drawn_at(&mut a, 33, 16);
        a.key(key(KeyCode::Esc));
        run_search(&mut a, "3333333333;");
        assert_eq!(picked(&a), "m1".parse().ok());
        let terminal = drawn_at(&mut a, 33, 16);
        assert!(cell_modifiers(&terminal, "3333333333;")
            .iter()
            .all(|m| m.contains(Modifier::REVERSED)));

        // Switching agents keeps the pane's last drawn width.
        a.switched();
        complete_history(&mut a, vec![message("m2", "chief", "@me", matrix)]);
        run_search(&mut a, "3333333333;");
        assert_eq!(picked(&a), "m2".parse().ok());
    }

    #[test]
    fn search_finds_phrase_spanning_wrapped_table_cell_after_narrow_draw() {
        let table = "| Item | Notes | Status |\n\
                     |---|---|---|\n\
                     | one | the quick brown fox jumps over the lazy dog near the river | ready |";
        let mut a = app(Kind::Talk);
        complete_history(&mut a, vec![message("m1", "chief", "@me", table)]);

        // Draw at 48 columns and verify the target phrase actually wraps across table rows.
        let terminal = drawn_at(&mut a, 48, 16);
        let screen: String = (0..16)
            .map(|y| {
                (0..48)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !screen.contains("jumps over"),
            "expected phrase to wrap across rows at 48 cols:\n{screen}"
        );

        // Wide fallback still matches the phrase inside the wrapped table cell.
        run_search(&mut a, "jumps over");
        assert_eq!(picked(&a), "m1".parse().ok());
        assert_eq!(
            footer(&a),
            "NORMAL  /jumps over · n older · N newer · Esc ends"
        );
    }
}
