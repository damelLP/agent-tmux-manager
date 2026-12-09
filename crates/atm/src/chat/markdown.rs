//! A line-oriented Markdown subset for chat. Emphasis doesn't cross a newline. A table is drawn in columns. Web
//! links are blue and underlined, and come back with their place in the rows; code is never a link.

use super::app::{BLUE, BOLD, DIM};
use super::copy::Join;
use super::links::{self, Link};
use super::text::{clean, width, wrap, wrap_body};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::collections::HashMap;
use std::ops::Range;

mod math;
use math::{Closers, Math};
mod tex;
mod web;
pub(crate) use web::{html, html_with_file_marks};

const ITALIC: Style = Style::new().add_modifier(Modifier::ITALIC);
const CODE: Style = Style::new().fg(Color::Cyan);
/// Blue and underlined, all of it: code in a link's text takes the link's colour.
const LINK: Style = BLUE.add_modifier(Modifier::UNDERLINED);

/// A character as shown: its style, and which of the message's links it is part of.
type Shown = (char, Style, Option<usize>);
/// A stretch of a link in a line's wrapped rows: row, column, columns, and which of the message's links.
type Stretch = (usize, usize, usize, usize);

enum Block<'a> {
    Text(&'a str, Style),
    Quote(&'a str),
    Code(&'a str),
    Math(&'a [&'a str]),
    Rule,
    /// A table's lines as typed: its header, its line of dashes, then its rows.
    Table(Vec<&'a str>),
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Centre,
    Right,
}

fn fence_marks(text: &str) -> (Option<u8>, usize, &str) {
    let marker = text
        .as_bytes()
        .first()
        .copied()
        .filter(|c| matches!(c, b'`' | b'~'));
    let marks = marker.map_or(0, |c| text.bytes().take_while(|b| *b == c).count());
    (marker, marks, text.get(marks..).unwrap_or_default())
}

fn opens_fence((marker, marks, after): (Option<u8>, usize, &str)) -> bool {
    marks >= 3 && (marker != Some(b'`') || !after.contains('`'))
}

/// Classifies lines and leaves out the fences. A fence closes only with the same marker and at least as many marks.
/// A table is a line with a `|`, a line of dashes with as many cells, and the lines with a `|` that follow.
fn blocks<'a>(lines: &'a [&'a str]) -> Vec<Block<'a>> {
    blocks_with_boundary(lines, |_| false)
}

fn blocks_with_boundary<'a>(
    lines: &'a [&'a str],
    boundary: impl Fn(&str) -> bool,
) -> Vec<Block<'a>> {
    let mut out = Vec::new();
    let mut fence = None;
    let mut no_display_end = HashMap::new();
    let mut at = 0;
    'blocks: while let Some(line_ref @ &line) = lines.get(at) {
        at += 1;
        let text = line.trim_start_matches(' ');
        let (marker, marks, after_marks) = fence_marks(text);
        if let Some((open, count)) = fence {
            if marker == Some(open) && marks >= count && after_marks.trim().is_empty() {
                fence = None;
            } else {
                out.push(Block::Code(line));
            }
            continue;
        }
        if opens_fence((marker, marks, after_marks)) {
            fence = marker.map(|c| (c, marks));
            continue;
        }
        if let Some(kind) = Math::display_start(text) {
            let bare = matches!(kind, Math::Environment(_));
            if bare && kind.display_end(text) {
                out.push(Block::Math(std::slice::from_ref(line_ref)));
                continue;
            }
            let no_end = no_display_end.entry(kind).or_insert(0);
            if at > *no_end
                && (bare || {
                    // A one-line delimited formula and any following text go to the inline parser.
                    let chars: Vec<_> = text.chars().collect();
                    Closers::new(&chars)
                        .formula(&chars, 0, chars.len())
                        .is_none()
                })
            {
                // Don't pair delimiters across code fences or explicit message-file lines.
                // Remember failed limits so unclosed openers don't repeatedly scan to the end.
                for (i, &next) in lines.iter().enumerate().skip(at) {
                    if boundary(next) || opens_fence(fence_marks(next.trim_start_matches(' '))) {
                        *no_end = i;
                        break;
                    }
                    if kind.display_end(next) {
                        if let Some(source) = lines.get(at - 1..=i) {
                            out.push(Block::Math(source));
                            at = i + 1;
                            continue 'blocks;
                        }
                    }
                    *no_end = i;
                }
            }
        }
        if line.contains('|') {
            if let Some((dashes, rest)) = lines.get(at..).and_then(|tail| tail.split_first()) {
                if aligns(dashes).is_some_and(|d| d.len() == cells(line).len()) {
                    let mut table = vec![line, *dashes];
                    table.extend(rest.iter().copied().take_while(|row| {
                        row.contains('|')
                            && Math::display_start(row.trim_start_matches(' ')).is_none()
                    }));
                    at += table.len() - 1;
                    out.push(Block::Table(table));
                    continue;
                }
            }
        }
        if is_rule(text) {
            out.push(Block::Rule);
            continue;
        }
        let heading = text.trim_start_matches('#');
        let hashes = text.len() - heading.len();
        out.push(if (1..=6).contains(&hashes) && heading.starts_with(' ') {
            Block::Text(heading.trim_start_matches(' '), BOLD)
        } else if let Some(quote) = text.strip_prefix('>') {
            Block::Quote(quote.strip_prefix(' ').unwrap_or(quote))
        } else {
            Block::Text(line, Style::new())
        });
    }
    out
}

/// A table line's cells: split at each `|` (`\|` is a `|` inside a cell), less the pipes at its two ends.
fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let mut cells = Vec::new();
    let mut cell = String::new();
    let chars: Vec<_> = line.strip_prefix('|').unwrap_or(line).chars().collect();
    let ends = Closers::new(&chars);
    let ticks = code_closers(&chars);
    let mut code_end = 0;
    let mut escaped_at = None;
    let mut at = 0;
    while let Some(&c) = chars.get(at) {
        if at >= code_end && escaped_at != Some(at) {
            if let Some((_, end)) = ends.formula(&chars, at, chars.len()) {
                cell.extend(chars.get(at..end).into_iter().flatten());
                at = end;
                continue;
            }
            if let Some(&end) = ticks.get(&at) {
                let ticks = chars
                    .get(end..)
                    .into_iter()
                    .flatten()
                    .take_while(|&&c| c == '`');
                code_end = end + ticks.count();
            }
            if c == '\\' && matches!(chars.get(at + 1), Some('\\' | '`')) {
                escaped_at = Some(at + 1);
            }
        }
        at += 1;
        match c {
            '\\' if chars.get(at) == Some(&'|') => {
                cell.push('|');
                at += 1;
            }
            '|' => {
                cells.push(cell.trim().to_owned());
                cell.clear();
                code_end = 0;
            }
            c => cell.push(c),
        }
    }
    // After the closing pipe there is no cell.
    if cells.is_empty() || !cell.trim().is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

/// How a table's line of dashes aligns each column, if `line` is one: every cell is dashes, with a colon at an
/// end to align that way.
fn aligns(line: &str) -> Option<Vec<Align>> {
    if !line.contains('-') {
        return None;
    }
    cells(line)
        .iter()
        .map(|cell| {
            let dashes = cell.trim_matches(':');
            let align = match (cell.starts_with(':'), cell.ends_with(':')) {
                (true, true) => Align::Centre,
                (false, true) => Align::Right,
                _ => Align::Left,
            };
            (!dashes.is_empty() && dashes.chars().all(|c| c == '-')).then_some(align)
        })
        .collect()
}

/// A table in at most `max` columns: its columns lined up two spaces apart, the header bold over a rule, and
/// cells wrapped when it is too wide (the widest columns give way first). Also each stretch of a link in it.
/// `None` when `max` has no room for a column each: the table then stays as typed.
fn table(
    lines: &[&str],
    max: usize,
    targets: &mut Vec<String>,
) -> Option<(Vec<Vec<Span<'static>>>, Vec<Stretch>)> {
    const GAP: usize = 2;
    let [head, dashes, body @ ..] = lines else {
        return None;
    };
    let aligns = aligns(dashes)?;
    let columns = aligns.len();
    let room = max
        .checked_sub(GAP * columns.checked_sub(1)?)
        .filter(|room| *room >= columns)?;
    // Each row's cells as styled characters: a row short of cells has empty ones, and cells beyond the header's
    // are left out.
    let rows: Vec<Vec<Vec<Shown>>> = std::iter::once(head)
        .chain(body)
        .enumerate()
        .map(|(row, line)| {
            let base = if row == 0 { BOLD } else { Style::new() };
            let mut cells = cells(line);
            cells.resize(columns, String::new());
            cells
                .iter()
                .map(|cell| styled(cell, base, targets))
                .collect()
        })
        .collect();
    let mut widths = vec![1; columns];
    for row in &rows {
        for (wide, cell) in widths.iter_mut().zip(row) {
            *wide = (*wide).max(width(&plain(cell)));
        }
    }
    let mut cap = widths.iter().copied().max().unwrap_or(1);
    while widths.iter().map(|w| (*w).min(cap)).sum::<usize>() > room {
        cap -= 1;
    }
    widths.iter_mut().for_each(|w| *w = (*w).min(cap));
    let layout: Vec<_> = widths
        .iter()
        .copied()
        .zip(aligns)
        .scan(0, |start, (wide, align)| {
            let column = (*start, wide, align);
            *start += wide + GAP;
            Some(column)
        })
        .collect();
    let span_width = |spans: &[Span]| spans.iter().map(|span| width(&span.content)).sum::<usize>();
    let indent = |(start, wide, align), spans: &[Span]| {
        let spare = wide - span_width(spans);
        start
            + match align {
                Align::Left => 0,
                Align::Centre => spare / 2,
                Align::Right => spare,
            }
    };
    let mut out: Vec<Vec<Span<'static>>> = Vec::new();
    let mut parts = Vec::new();
    for (n, row) in rows.iter().enumerate() {
        let wrapped: Vec<_> = row
            .iter()
            .zip(&layout)
            .map(|(cell, &column @ (_, wide, _))| {
                let (rows, links) = restyle(wrap(&plain(cell), wide), cell);
                // An individual wide character may not fit the column even after wrapping.
                rows.iter()
                    .all(|row| span_width(row) <= wide)
                    .then_some((column, rows, links))
            })
            .collect::<Option<_>>()?;
        let first = out.len();
        let height = wrapped
            .iter()
            .map(|(_, cell, _)| cell.len())
            .max()
            .unwrap_or(1);
        for k in 0..height {
            let mut line = Vec::new();
            let mut used = 0;
            for (column, cell, _) in &wrapped {
                let Some(spans) = cell.get(k).filter(|spans| !spans.is_empty()) else {
                    continue;
                };
                // Spaces up to where this cell's text starts; a row's last cell is not padded.
                let from = indent(*column, spans);
                line.push(Span::raw(" ".repeat(from - used)));
                line.extend(spans.iter().cloned());
                used = from + span_width(spans);
            }
            out.push(line);
        }
        for (column, cell, links) in wrapped {
            for (k, col, width_, link) in links {
                let spans = cell.get(k).map_or(&[][..], Vec::as_slice);
                parts.push((first + k, indent(column, spans) + col, width_, link));
            }
        }
        if n == 0 {
            let mut rule = Vec::new();
            for (c, width_) in widths.iter().enumerate() {
                if c > 0 {
                    rule.push(Span::raw(" ".repeat(GAP)));
                }
                rule.push(Span::styled("─".repeat(*width_), DIM));
            }
            out.push(rule);
        }
    }
    Some((out, parts))
}

/// `body` as wrapped rows of styled spans, and where its links are in them.
#[cfg(test)]
pub fn rows(body: &str, max: usize) -> (Vec<Vec<Span<'static>>>, Vec<Link>) {
    let (rows, links, _) = rows_cut(body, max);
    (rows, links)
}

/// What of a row is text to copy: how many of its first columns are not (a quote's bar, the indent a wrap
/// added), and how it joins the row above. `None` for a row with no text of the message's (a rule).
pub type Kept = Option<(usize, Join)>;

/// `rows`, and for each row what of it is text to copy.
pub fn rows_cut(body: &str, max: usize) -> (Vec<Vec<Span<'static>>>, Vec<Link>, Vec<Kept>) {
    if max == 0 {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let mut out = Vec::new();
    let mut kept: Vec<Kept> = Vec::new();
    let mut targets = Vec::new();
    let mut links = Vec::new();
    let cleaned = clean(body);
    // A table with no room for its columns is shown as typed, line by line.
    let lines: Vec<_> = cleaned.split('\n').collect();
    let mut blocks = std::collections::VecDeque::from(blocks(&lines));
    while let Some(block) = blocks.pop_front() {
        let (text, base, prefix) = match block {
            Block::Rule => {
                out.push(vec![Span::styled("─".repeat(max), DIM)]);
                kept.push(None);
                continue;
            }
            Block::Code(line) => {
                // A line of code too long for the pane is broken anywhere: copied, it is one line again.
                for (n, row) in chunks(line, max).into_iter().enumerate() {
                    out.push(vec![Span::styled(row, CODE)]);
                    kept.push(Some((0, if n == 0 { Join::Line } else { Join::Tight })));
                }
                continue;
            }
            Block::Math(lines) => {
                let joined = lines.join(" ");
                if let Some(drawn) =
                    display_block_source(&joined).and_then(|source| tex::draw_display(source, max))
                {
                    push_formula(drawn, Style::new(), max, &mut out, &mut kept);
                    continue;
                }
                for line in lines {
                    let chars = literal(line, Style::new());
                    let wrapped = wrap_body(line, max);
                    kept.extend(joins(&wrapped, &chars).into_iter().map(Some));
                    out.extend(restyle(wrapped, &chars).0);
                }
                continue;
            }
            Block::Table(lines) => {
                match table(&lines, max, &mut targets) {
                    Some((rows, parts)) => {
                        links.extend(parts.into_iter().filter_map(|(row, col, width_, link)| {
                            Some(Link {
                                row: out.len() + row,
                                col,
                                width: width_,
                                target: targets.get(link)?.clone(),
                            })
                        }));
                        // A table is copied as it is drawn, less the rule under its header.
                        for row in rows {
                            let rule = row
                                .iter()
                                .all(|span| span.content.chars().all(|c| c == '─' || c == ' '));
                            kept.push((!rule).then_some((0, Join::Line)));
                            out.push(row);
                        }
                    }
                    None => {
                        for line in lines.into_iter().rev() {
                            blocks.push_front(Block::Text(line, Style::new()));
                        }
                    }
                }
                continue;
            }
            Block::Quote(text) => (text, ITALIC, if max >= 4 { "│ " } else { "" }),
            Block::Text(text, style) => {
                if style == Style::new() {
                    if let Some(drawn) =
                        display_source(text).and_then(|source| tex::draw_display(source, max))
                    {
                        push_formula(drawn, style, max, &mut out, &mut kept);
                        continue;
                    }
                }
                (text, style, "")
            }
        };
        let chars = styled(text, base, &mut targets);
        let wrapped = wrap_body(&plain(&chars), max - width(prefix));
        kept.extend(
            joins(&wrapped, &chars)
                .into_iter()
                .map(|(skip, join)| Some((width(prefix) + skip, join))),
        );
        let (rows, parts) = restyle(wrapped, &chars);
        links.extend(parts.into_iter().filter_map(|(row, col, width_, link)| {
            Some(Link {
                row: out.len() + row,
                col: width(prefix) + col,
                width: width_,
                target: targets.get(link)?.clone(),
            })
        }));
        for mut row in rows {
            if !prefix.is_empty() {
                row.insert(0, Span::styled(prefix, DIM));
            }
            out.push(row);
        }
    }
    (out, links, kept)
}

/// Only a display delimiter pair that fills this line (or a joined display block).
fn display_source(text: &str) -> Option<&str> {
    let text = text.trim();
    let kind = Math::display_start(text)?;
    let chars: Vec<_> = text.chars().collect();
    let (_, end) = Closers::new(&chars).formula(&chars, 0, chars.len())?;
    if end != chars.len() {
        return None;
    }
    kind.source(text)
}

// A Markdown display block may already be a bare environment; do not strip a delimiter it lacks.
fn display_block_source(text: &str) -> Option<&str> {
    let text = text.trim();
    Math::display_start(text)?.source(text)
}

fn formula_chars(row: tex::Row, base: Style, link: Option<usize>) -> impl Iterator<Item = Shown> {
    row.into_iter()
        .map(move |(c, style)| (c, base.patch(style), link))
}

fn push_formula(
    drawn: tex::Drawn,
    base: Style,
    max: usize,
    out: &mut Vec<Vec<Span<'static>>>,
    kept: &mut Vec<Kept>,
) {
    let wrap_line = drawn.rows.len() == 1 && drawn.width > max;
    for row in drawn.rows {
        let chars: Vec<_> = formula_chars(row, base, None).collect();
        let text = plain(&chars);
        if wrap_line {
            // A formula starting with a minus or number is not a Markdown list item.
            let wrapped = wrap(&text, max);
            kept.extend(joins(&wrapped, &chars).into_iter().map(Some));
            out.extend(restyle(wrapped, &chars).0);
        } else {
            // Each row of a box is its own line, with its middle-row alignment intact.
            kept.push(Some((0, Join::Line)));
            out.extend(restyle(vec![text], &chars).0);
        }
    }
}

/// For each of a line's wrapped `rows`: the columns of indent the wrap put before it, and how it joins the row
/// above. A row after the first continues the line: at a space the wrap dropped, or inside a word.
fn joins(rows: &[String], chars: &[Shown]) -> Vec<(usize, Join)> {
    let mut at = 0;
    rows.iter()
        .enumerate()
        .map(|(n, row)| {
            let text = row.trim_start_matches(' ');
            let mut spaces = 0;
            let mut first = true;
            for c in text.chars().filter(|c| *c != ' ') {
                // As `restyle` reads them: the rows' characters are the line's in order, less dropped spaces.
                while chars.get(at).is_some_and(|(next, ..)| *next == ' ') {
                    at += 1;
                    spaces += usize::from(first);
                }
                first = false;
                if chars.get(at).is_some_and(|(next, ..)| *next == c) {
                    at += 1;
                }
            }
            match n {
                0 => (0, Join::Line),
                _ if spaces > 0 => (row.len() - text.len(), Join::Space),
                _ => (row.len() - text.len(), Join::Tight),
            }
        })
        .collect()
}

/// The first nonempty rendered line, without decoration, for one-line reply previews.
pub fn preview(body: &str) -> String {
    let cleaned = clean(body);
    let lines: Vec<_> = cleaned.split('\n').collect();
    blocks(&lines)
        .into_iter()
        .find_map(|line| {
            let text = match line {
                Block::Text(text, style) if style == Style::new() => display_preview(text)
                    .unwrap_or_else(|| plain(&styled(text, Style::new(), &mut Vec::new()))),
                Block::Text(text, _) | Block::Quote(text) => {
                    plain(&styled(text, Style::new(), &mut Vec::new()))
                }
                Block::Code(text) => text.to_owned(),
                Block::Math(lines) => display_block_source(&lines.join(" "))
                    .and_then(formula_preview)
                    .unwrap_or_else(|| lines.first().copied().unwrap_or_default().to_owned()),
                Block::Rule => return None,
                // A table by its header.
                Block::Table(lines) => plain(&styled(
                    &cells(lines.first()?).join(" "),
                    Style::new(),
                    &mut Vec::new(),
                )),
            };
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
        .unwrap_or_default()
}

fn display_preview(text: &str) -> Option<String> {
    formula_preview(display_source(text)?)
}

fn formula_preview(source: &str) -> Option<String> {
    let row = tex::draw_display(source, 0)?.into_line()?;
    Some(row.into_iter().map(|(c, _)| c).collect())
}

/// A line of three or more `-`, `*` or `_` and nothing else.
fn is_rule(text: &str) -> bool {
    let text = text.trim_end();
    let mut chars = text.chars().filter(|c| *c != ' ');
    match chars.next() {
        Some(first @ ('-' | '*' | '_')) => {
            text.chars().filter(|c| *c == first).count() >= 3 && chars.all(|c| c == first)
        }
        _ => false,
    }
}

/// `text` in rows of at most `max` columns, broken wherever a row ends.
fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = width(c.encode_utf8(&mut [0; 4]));
        if used + w > max && used > 0 {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push(c);
        used += w;
    }
    rows.push(row);
    rows
}

fn plain(chars: &[Shown]) -> String {
    chars.iter().map(|(c, ..)| *c).collect()
}

/// One inline token. `text` points at its visible contents (without escapes or code ticks).
struct Token<'a> {
    text: &'a [char],
    style: Style,
    /// Nearest possible closing emphasis token, if this run can open one.
    close: Option<usize>,
    /// The link it is part of, as a place in the message's targets.
    link: Option<usize>,
    math: Option<Math>,
}

fn literal(text: &str, base: Style) -> Vec<Shown> {
    text.chars().map(|c| (c, base, None)).collect()
}

fn styled(text: &str, base: Style, targets: &mut Vec<String>) -> Vec<Shown> {
    let mut formulas = Vec::new();
    let chars = styled_with_math(text, base, targets, &mut formulas);
    if formulas.is_empty() {
        return chars;
    }
    let mut out = Vec::new();
    let mut at = 0;
    for (range, kind) in formulas {
        out.extend(chars.get(at..range.start).into_iter().flatten().copied());
        at = range.end;
        let Some(formula) = chars.get(range) else {
            continue;
        };
        let source: String = formula.iter().map(|(c, ..)| *c).collect();
        match kind
            .source(&source)
            .and_then(tex::draw)
            .and_then(tex::Drawn::into_line)
        {
            Some(row) => {
                if let Some(&(_, style, link)) = formula.first() {
                    out.extend(formula_chars(row, style, link));
                }
            }
            None => out.extend_from_slice(formula),
        }
    }
    out.extend(chars.get(at..).into_iter().flatten().copied());
    out
}

/// Parse code, formulae, escapes and links before pairing emphasis runs. Each link's target is
/// added to `targets`. Formula ranges are offsets into the final styled characters, for the web.
fn styled_with_math(
    text: &str,
    base: Style,
    targets: &mut Vec<String>,
    formulas: &mut Vec<(Range<usize>, Math)>,
) -> Vec<Shown> {
    // Most lines have no inline syntax.
    if !text.contains(['\\', '`', '*', '_', '$']) && !text.contains("http") {
        return literal(text, base);
    }
    let chars: Vec<_> = text.chars().collect();
    let found = if text.contains("http") {
        links::find(&chars)
    } else {
        HashMap::new()
    };
    let ticks = if text.contains('`') {
        code_closers(&chars)
    } else {
        HashMap::new()
    };
    let ends = if text.contains(['\\', '$']) {
        Closers::new(&chars)
    } else {
        Closers::default()
    };
    let mut tokens = Vec::new();
    let mut emphasis = Vec::new();
    let mut at = 0;
    // The markdown link whose text is being read: its target's place, where its text ends, where the line goes on.
    let mut inside: Option<(usize, usize, usize)> = None;
    while let Some(&c) = chars.get(at) {
        match inside {
            Some((_, end, next)) if at >= end => {
                (at, inside) = (next, None);
                continue;
            }
            None => {
                // Code comes first: a link that starts inside it is never reached.
                if let Some((link, shown)) = found
                    .get(&at)
                    .and_then(|link| Some((link, chars.get(link.shown.clone())?)))
                {
                    targets.push(link.target.clone());
                    let link_at = targets.len() - 1;
                    if link.literal {
                        tokens.push(Token {
                            text: shown,
                            style: Style::new(),
                            close: None,
                            link: Some(link_at),
                            math: None,
                        });
                        at = link.next;
                    } else {
                        inside = Some((link_at, link.shown.end, link.next));
                        at = link.shown.start;
                    }
                    continue;
                }
            }
            Some(_) => {}
        }
        // A run of marks or a code span ends with the link's text.
        let limit = inside.map_or(chars.len(), |(_, end, _)| end);
        if let Some((kind, end)) = ends.formula(&chars, at, limit) {
            if let Some(text) = chars.get(at..end) {
                tokens.push(Token {
                    text,
                    style: Style::new(),
                    close: None,
                    link: inside.map(|(link, ..)| link),
                    math: Some(kind),
                });
                at = end;
                continue;
            }
        }
        let (start, end, next, style) = match c {
            '\\' if chars
                .get(at + 1)
                .is_some_and(|c| matches!(c, '\\' | '`' | '*' | '_' | '#' | '>' | '-' | '~')) =>
            {
                (at + 1, at + 2, at + 2, Style::new())
            }
            '`' | '*' | '_' => {
                let Some(run) = chars.get(at..limit) else {
                    break;
                };
                let len = run.iter().take_while(|n| **n == c).count();
                if let Some(&close) = ticks.get(&at).filter(|close| **close + len <= limit) {
                    (at + len, close, close + len, CODE)
                } else {
                    if matches!(c, '*' | '_') && len <= 3 {
                        let before = at.checked_sub(1).and_then(|i| chars.get(i)).copied();
                        let after = chars.get(at + len).copied();
                        let opens = after.is_some_and(|c| !c.is_whitespace())
                            && (c == '*' || !before.is_some_and(char::is_alphanumeric));
                        let closes = before.is_some_and(|c| !c.is_whitespace())
                            && (c == '*' || !after.is_some_and(char::is_alphanumeric));
                        let kind = len - 1 + if c == '_' { 3 } else { 0 };
                        emphasis.push((tokens.len(), kind, opens, closes));
                    }
                    (at, at + len, at + len, Style::new())
                }
            }
            _ => (at, at + 1, at + 1, Style::new()),
        };
        let Some(text) = chars.get(start..end) else {
            break;
        };
        tokens.push(Token {
            text,
            style,
            close: None,
            link: inside.map(|(link, ..)| link),
            math: None,
        });
        at = next;
    }
    let mut nearest = [None; 6];
    for (i, kind, opens, closes) in emphasis.into_iter().rev() {
        let Some(closer) = nearest.get_mut(kind) else {
            continue;
        };
        if opens {
            if let Some(token) = tokens.get_mut(i) {
                token.close = closer.filter(|&j| j > i + 1);
            }
        }
        if closes {
            *closer = Some(i);
        }
    }
    let mut out = Vec::new();
    let mut scopes = Vec::new();
    let mut style = base;
    for (i, token) in tokens.into_iter().enumerate() {
        if let Some((_, enclosing)) = scopes.pop_if(|&mut (end, _)| i == end) {
            style = enclosing;
        } else if let Some(end) = token
            .close
            .filter(|&end| scopes.last().is_none_or(|&(outer, _)| end < outer))
        {
            scopes.push((end, style));
            if token.text.len() >= 2 {
                style = style.patch(BOLD);
            }
            if token.text.len() != 2 {
                style = style.patch(ITALIC);
            }
        } else {
            if let Some(kind) = token.math {
                formulas.push((out.len()..out.len() + token.text.len(), kind));
            }
            let style = style.patch(token.style);
            let style = if token.link.is_some() {
                style.patch(LINK)
            } else {
                style
            };
            out.extend(token.text.iter().map(|&ch| (ch, style, token.link)));
        }
    }
    out
}

/// The next tick run of the same length can close inline code. Backslashes inside code are literal.
fn code_closers(chars: &[char]) -> HashMap<usize, usize> {
    let mut ticks = HashMap::new();
    let mut next = HashMap::new();
    let mut end = chars.len();
    while let Some((last, before)) = chars.get(..end).and_then(|prefix| prefix.split_last()) {
        if *last == '`' {
            let count = 1 + before.iter().rev().take_while(|c| **c == '`').count();
            if let Some(close) = next.insert(count, end - count) {
                ticks.insert(end - count, close);
            }
            end -= count;
        } else {
            end -= 1;
        }
    }
    ticks
}

/// The wrapped `rows` of a line with each character's style put back, and each stretch of a link in them.
/// Wrapping only drops spaces and adds indents, so the rows' characters are the line's in order.
fn restyle(rows: Vec<String>, chars: &[Shown]) -> (Vec<Vec<Span<'static>>>, Vec<Stretch>) {
    let mut at = 0;
    let mut parts = Vec::new();
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(n, row)| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut text = String::new();
            let mut text_style = Style::new();
            let mut indent = true;
            let mut col = 0;
            // The link being crossed, and the column it began at in this row.
            let mut crossing: Option<(usize, usize)> = None;
            for c in row.chars() {
                if c != ' ' {
                    indent = false;
                    // Past the spaces the wrap dropped, and the line's own indent.
                    while chars.get(at).is_some_and(|(next, ..)| *next == ' ') {
                        at += 1;
                    }
                }
                let (style, link) = match chars.get(at) {
                    Some((next, style, link)) if *next == c && !indent => {
                        at += 1;
                        (*style, *link)
                    }
                    // The row's indent: the line's own, or one the wrap added.
                    _ => (Style::new(), None),
                };
                if style != text_style && !text.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut text), text_style));
                }
                text_style = style;
                text.push(c);
                if link != crossing.map(|(link, _)| link) {
                    if let Some((link, from)) = crossing {
                        parts.push((n, from, col - from, link));
                    }
                    crossing = link.map(|link| (link, col));
                }
                col += width(c.encode_utf8(&mut [0; 4]));
            }
            if !text.is_empty() {
                spans.push(Span::styled(text, text_style));
            }
            if let Some((link, from)) = crossing {
                parts.push((n, from, col - from, link));
            }
            spans
        })
        .collect();
    (rows, parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows as text, with `[u]`, `[b]`, `[i]`, `[c]`, `[d]` before each span that is a link, bold, italic, code or
    /// dim.
    fn shown(body: &str, max: usize) -> Vec<String> {
        rows(body, max)
            .0
            .into_iter()
            .map(|row| {
                row.iter()
                    .map(|span| {
                        let s = span.style;
                        let mut tag = String::new();
                        if s.add_modifier.contains(Modifier::UNDERLINED) {
                            tag.push('u');
                        }
                        if s.add_modifier.contains(Modifier::BOLD) {
                            tag.push('b');
                        }
                        if s.add_modifier.contains(Modifier::ITALIC) {
                            tag.push('i');
                        }
                        if s.fg == Some(Color::Cyan) {
                            tag.push('c');
                        }
                        if s.fg == DIM.fg {
                            tag.push('d');
                        }
                        match tag.as_str() {
                            "" => span.content.to_string(),
                            tag => format!("[{tag}]{}[/]", span.content),
                        }
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn bare_display_environment_is_literal_in_rows_and_preview() {
        let source = "  \\begin{align*}\n_x_ &= *y* \\\\\n  &= z\n  \\end{align*}";
        assert_eq!(shown(source, 80), source.lines().collect::<Vec<_>>());
        assert_eq!(preview(source), r"\begin{align*}");
    }

    #[test]
    fn unclosed_display_environments_only_look_ahead_once_per_kind() {
        let mut lines = vec![r"\begin{align*}"; 100];
        lines.extend([r"\begin{align}", "x", r"\end{align}"]);
        let scanned = std::cell::Cell::new(0);
        let blocks = blocks_with_boundary(&lines, |_| {
            scanned.set(scanned.get() + 1);
            false
        });
        assert_eq!(scanned.get(), lines.len() + 1);
        assert_eq!(blocks.len(), 101);
        assert!(matches!(
            blocks.last(),
            Some(Block::Math([r"\begin{align}", "x", r"\end{align}"]))
        ));
    }

    #[test]
    fn marks_become_styles_and_are_left_out() {
        assert_eq!(
            shown(
                "### Two checks\nthe **bold** and *slanted* and `code` words",
                60
            ),
            [
                "[b]Two checks[/]",
                "the [b]bold[/] and [i]slanted[/] and [c]code[/] words"
            ]
        );
        assert_eq!(
            shown("***both*** and __bold__ and _slanted_", 60),
            ["[bi]both[/] and [b]bold[/] and [i]slanted[/]"]
        );
        // Bold with code and italics inside it.
        assert_eq!(
            shown("**`claude`**: bare *(and future `codex`)*", 60),
            ["[bc]claude[/]: bare [i](and future [/][ic]codex[/][i])[/]"]
        );
    }

    /// Rows as plain text.
    fn plain_rows(body: &str, max: usize) -> Vec<String> {
        rows(body, max)
            .0
            .iter()
            .map(|row| row.iter().map(|span| span.content.as_ref()).collect())
            .collect()
    }

    const MONITORS: &str = "\
| | Your Samsung | Dell 32 Plus |
|---|---|---|
| Size | 31.5\", 4K | 31.5\", 4K |
| Refresh rate | 60Hz | **120Hz** |
| Ports | HDMI | 2× HDMI 2.1, DisplayPort 1.2 |";

    #[test]
    fn a_table_is_drawn_in_columns_with_a_bold_header_over_a_rule() {
        assert_eq!(
            plain_rows(MONITORS, 80),
            [
                "              Your Samsung  Dell 32 Plus",
                "────────────  ────────────  ────────────────────────────",
                "Size          31.5\", 4K     31.5\", 4K",
                "Refresh rate  60Hz          120Hz",
                "Ports         HDMI          2× HDMI 2.1, DisplayPort 1.2",
            ]
        );
        let styled = shown(MONITORS, 80);
        assert_eq!(
            styled[0],
            "              [b]Your Samsung[/]  [b]Dell 32 Plus[/]"
        );
        assert!(styled[1].starts_with("[d]────────────[/]  [d]─"));
        assert_eq!(styled[3], "Refresh rate  60Hz          [b]120Hz[/]");
        // Text around it is as before, and so is a line with pipes that is no table.
        assert_eq!(
            plain_rows("before\n\na | b\n-|-\n1 | 2\nafter\n\nx | y | z", 40),
            [
                "before",
                "",
                "a  b",
                "─  ─",
                "1  2",
                "after",
                "",
                "x | y | z"
            ]
        );
        // The line of dashes must have a cell for each of the header's.
        assert_eq!(
            plain_rows("a | b\n---\nc | d", 40),
            ["a | b", "─".repeat(40).as_str(), "c | d"]
        );
        // Inside a code fence a table is code.
        assert_eq!(
            shown("```\na | b\n-|-\n```", 40),
            ["[c]a | b[/]", "[c]-|-[/]"]
        );
    }

    #[test]
    fn a_table_too_wide_wraps_in_its_widest_columns_first() {
        let rows = plain_rows(MONITORS, 40);
        assert_eq!(
            rows,
            [
                "              Your Samsung  Dell 32 Plus",
                "────────────  ────────────  ────────────",
                "Size          31.5\", 4K     31.5\", 4K",
                "Refresh rate  60Hz          120Hz",
                "Ports         HDMI          2× HDMI 2.1,",
                "                            DisplayPort",
                "                            1.2",
            ]
        );
        for max in [1, 5, 8, 12, 20, 33, 40, 200] {
            for row in plain_rows(MONITORS, max) {
                assert!(width(&row) <= max, "{max}: '{row}'");
            }
        }
        // No room for a column each: as typed, wrapped like any text.
        assert_eq!(plain_rows("a|b|c|d\n-|-|-|-\n1|2|3|4", 9)[0], "a|b|c|d");
        // After wrapping, a double-width character still cannot fit a one-column cell.
        assert_eq!(plain_rows("界|x\n-|-", 4), ["界|x", "-|-"]);
    }

    #[test]
    fn a_table_aligns_pads_and_keeps_its_links() {
        assert_eq!(
            plain_rows(
                "| n | name | note |\n|--:|:-:|:--|\n| 1 | ab | x |\n| 100 | abcdef |",
                40
            ),
            [
                "  n   name   note",
                "───  ──────  ────",
                "  1    ab    x",
                "100  abcdef"
            ],
            "right, centre, left; a row short of cells has empty ones"
        );
        assert_eq!(
            plain_rows(r"| a \| b | c |", 40)[0],
            r"| a \| b | c |",
            "one line is no table"
        );
        assert_eq!(
            plain_rows("| a \\| b | c |\n|---|---|\n| 1 | 2 | 3 |", 40),
            ["a | b  c", "─────  ─", "1      2"],
            "an escaped pipe is a pipe in its cell; cells beyond the header's are left out"
        );
        let (rows, links) = rows(
            "| site | what |\n|---|---|\n| [docs](https://example.com/docs) | read |",
            40,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(links.len(), 1);
        assert_eq!(
            (
                links[0].row,
                links[0].col,
                links[0].width,
                links[0].target.as_str()
            ),
            (2, 0, 4, "https://example.com/docs")
        );
        let (_, links) = super::rows(
            "| what | site |\n|---|--:|\n| read | https://example.com/a |",
            40,
        );
        assert_eq!((links[0].row, links[0].col, links[0].width), (2, 6, 21));
        assert_eq!(preview("| **a** | b |\n|---|---|\n| 1 | 2 |"), "a b");
    }

    #[test]
    fn what_is_not_a_mark_stays() {
        for same in [
            "a snake_case_name and 2 * 3 * 4",
            "* a bullet with a star",
            "an open *star and an open `tick",
            "files *.rs and *.toml",
            "a | table | row",
        ] {
            assert_eq!(shown(same, 60), [same]);
        }
        assert_eq!(
            shown(r"a \*star\* and a \`tick\`", 60),
            ["a *star* and a `tick`"]
        );
        // Marks inside code are code.
        assert_eq!(shown("`a **b** _c_`", 60), ["[c]a **b** _c_[/]"]);
    }

    #[test]
    fn maths_replaces_the_source_in_rows_and_preview() {
        let sentence = r"Let \(f(x)=x^2\), so its derivative is $f'(x) = 2x$.";
        let drawn = "Let f(x) = x², so its derivative is f'(x) = 2x.";
        assert_eq!(shown(sentence, 80), [drawn]);
        assert_eq!(preview(sentence), drawn);
        let one_line = r"  \[\sum_{k=1}^{n} \frac{\sqrt{k^2+1}}{k+1} = \frac{\sqrt{2}}{2} + \cdots + \frac{\sqrt{n^2+1}}{n+1}\]";
        let sum = "∑ₖ₌₁ⁿ √(k²+1)/(k+1) = √2/2 + ⋯ + √(n²+1)/(n+1)";
        assert_eq!(shown(one_line, 80), [sum]);
        assert_eq!(preview(one_line), sum);
        let block = "$$\n x^2 +\n y^2 = z^2\n$$";
        assert_eq!(shown(block, 80), ["x² + y² = z²"]);
        assert_eq!(preview(block), "x² + y² = z²");
    }

    #[test]
    fn an_unknown_formula_stays_whole_in_rows_and_preview() {
        for same in [
            r"before \(\underbrace{a+b}_{n} + x^2\) after",
            r"before \({}^2x\) after",
            r"before \(a_1 * b_2 \\ & < >\) after",
            r"$$\frac{1}{$$",
            "it costs $5 and $10",
        ] {
            assert_eq!(shown(same, 80), [same]);
            assert_eq!(preview(same), same);
        }
        assert_eq!(
            shown(r"- \(a \unknown\)", 8),
            [r"- \(a", r"  \unkno", r"  wn\)"]
        );
        let display = "  \\[\n*a* + _b_ \\\\\n\\]";
        assert_eq!(shown(display, 80), display.lines().collect::<Vec<_>>());
        assert_eq!(preview(display), r"\[");
        assert_eq!(shown("$$\n*not closed*", 80), ["$$", "[i]not closed[/]"]);
    }

    #[test]
    fn maths_wraps_and_copy_joins_follow_the_drawing() {
        let (drawn, _, kept) = rows_cut(r"\[x^2 + y^2 = z^2\]", 6);
        let text: Vec<String> = drawn
            .iter()
            .map(|row| row.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text, ["x² +", "y² =", "z²"]);
        assert_eq!(
            kept,
            [
                Some((0, Join::Line)),
                Some((0, Join::Space)),
                Some((0, Join::Space))
            ]
        );
        assert_eq!(
            shown(r"\(\|A\mathbf{x}\|_2 \leq \sigma_1 \|\mathbf{x}\|_2\)", 80),
            ["‖A[b]x[/]‖₂ ≤ σ₁‖[b]x[/]‖₂"]
        );
        assert_eq!(shown(r"**a \(x^2\) b**", 80), ["[b]a x² b[/]"]);
    }

    #[test]
    fn a_display_matrix_is_a_box_and_each_row_copies_as_its_own_line() {
        let source = "$$\n\\begin{bmatrix} 1 & 2 \\\\\n3 & 4 \\end{bmatrix}\n$$";
        assert_eq!(plain_rows(source, 80), ["┌ 1  2 ┐", "└ 3  4 ┘"]);
        assert_eq!(
            rows_cut(source, 80).2,
            [Some((0, Join::Line)), Some((0, Join::Line))]
        );
        assert_eq!(preview(source), "[1 2; 3 4]");
        let equation = r"\[A\mathbf{x} = \begin{bmatrix} 2 & -1 \\ -1 & 2 \end{bmatrix} \begin{bmatrix} x_1 \\ x_2 \end{bmatrix} = \lambda \mathbf{x}\]";
        assert_eq!(
            shown(equation, 80),
            [
                "A[b]x[/] = ┌  2  -1 ┐ ┌ x₁ ┐ = λ[b]x[/]",
                "     └ -1   2 ┘ └ x₂ ┘     "
            ]
        );
    }

    #[test]
    fn matrices_draw_on_one_row_when_inline_or_too_wide_to_stack() {
        let matrix = r"\begin{bmatrix}1&200\\30&4\end{bmatrix}";
        for (source, drawn) in [
            (format!(r"a \({matrix}\)"), "a [1 200; 30 4]"),
            (format!(r"a $${matrix}$$"), "a [1 200; 30 4]"),
            (format!(r"\({matrix}\)"), "[1 200; 30 4]"),
            (format!(r"$${matrix}$$ after"), "[1 200; 30 4] after"),
        ] {
            assert_eq!(plain_rows(&source, 80), [drawn]);
        }
        let standalone = format!(r"\[{matrix}\]");
        assert_eq!(plain_rows(&standalone, 11), ["┌  1  200 ┐", "└ 30    4 ┘"]);
        assert_eq!(plain_rows(&standalone, 10), ["[1 200; 30", "4]"]);
        for env in ["array", "gather", "unknown"] {
            let source = format!(r"\[\begin{{{env}}}x^2&1\\2&3\end{{{env}}}\]");
            assert_eq!(plain_rows(&source, 80), [source.as_str()]);
        }
        let unclosed = r"\[\begin{bmatrix}1&2\\3&4 + x^2\]";
        assert_eq!(plain_rows(unclosed, 80), [unclosed]);
    }

    #[test]
    fn alignment_separates_pairs_without_widening_the_gap_inside_a_pair() {
        let source = r"\[\begin{aligned} a &= b & c &= d \\ e &= f \end{aligned}\]";
        assert_eq!(plain_rows(source, 13), ["a = b   c = d", "e = f        "]);
        assert_eq!(plain_rows(source, 12), wrap_body(source, 12));
        let three = r"\[\begin{aligned} a &= b & c &= d & e &= f \end{aligned}\]";
        assert_eq!(plain_rows(three, 80), ["a = b   c = d   e = f"]);
    }

    #[test]
    fn a_formula_with_no_visible_drawing_stays_as_written() {
        for same in [
            r"\[\begin{aligned} & \\ & \end{aligned}\]",
            r"\(\text{   }\)",
        ] {
            assert_eq!(plain_rows(same, 80), [same]);
            assert_eq!(preview(same), same);
        }
        let empty_block = "\\[\n\\begin{aligned} & \\\\\n& \\end{aligned}\n\\]";
        assert_eq!(
            plain_rows(empty_block, 80),
            empty_block.lines().collect::<Vec<_>>()
        );
    }

    #[test]
    fn alignments_and_cases_stay_as_written_inline_or_when_too_wide() {
        for source in [
            r"\begin{align} xyz &= abc \\ &= d \end{align}",
            r"\begin{cases} 12345 & \text{never} \\ 0 & \text{otherwise} \end{cases}",
        ] {
            let inline = format!(r"See \({source}\).");
            assert_eq!(plain_rows(&inline, 80), [inline.as_str()]);
            let display = format!(r"\[{source}\]");
            assert_eq!(plain_rows(&display, 8), wrap_body(&display, 8));
            assert_eq!(preview(&display), display);
        }
    }

    #[test]
    fn lists_hang_and_keep_their_styles_over_a_break() {
        assert_eq!(
            shown(
                "- **Typed items:** `SendParams` carry content\n  - nested *one*",
                22
            ),
            [
                "- [b]Typed items:[/]",
                "  [c]SendParams[/] carry",
                "  content",
                "  - nested [i]one[/]"
            ]
        );
        assert_eq!(
            shown("1. **one two three four five**", 12),
            ["1. [b]one two[/]", "   [b]three[/]", "   [b]four five[/]"]
        );
    }

    #[test]
    fn inline_and_fenced_code_use_cyan_without_changing_the_background() {
        for (source, expected) in [
            ("Use `inline` here", "inline"),
            ("```sh\n    block\n```", "    block"),
        ] {
            let drawn = rows(source, 60).0;
            let code = drawn
                .iter()
                .flatten()
                .find(|span| span.content == expected)
                .unwrap();
            assert_eq!(code.style.fg, Some(Color::Cyan));
            assert_eq!(code.style.bg, None);
            assert!(!code.style.add_modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn code_blocks_quotes_and_rules() {
        assert_eq!(
            shown(
                "before\n```rust\nlet x = **1**;\n    indented\n```\nafter",
                60
            ),
            [
                "before",
                "[c]let x = **1**;[/]",
                "[c]    indented[/]",
                "after"
            ]
        );
        // A long line of code breaks where the row ends.
        assert_eq!(
            shown("```\nabcdefghij\n```", 4),
            ["[c]abcd[/]", "[c]efgh[/]", "[c]ij[/]"]
        );
        assert_eq!(shown("> said *before*", 60), ["[d]│ [/][i]said before[/]"]);
        assert_eq!(shown("---", 5), ["[d]─────[/]"]);
        assert_eq!(shown("a\n\nb", 10), ["a", "", "b"]);
    }

    #[test]
    fn a_quoted_line_has_no_marks() {
        assert_eq!(
            preview("\n### Two **quick** checks\nnot this"),
            "Two quick checks"
        );
        assert_eq!(preview("  > plain `code`"), "plain code");
        assert_eq!(preview("```sh\necho **literal**\n```"), "echo **literal**");
    }

    #[test]
    fn no_row_is_wider_than_asked() {
        let body = "### A heading that is long enough to wrap twice over\n- **bold** `code` *it* and more words\n\
                    > a quoted line that is long\n```\nsome code that is long\n```\n日本語の文章です";
        for max in 1..40 {
            for row in rows(body, max).0 {
                let text: String = row.iter().map(|s| s.content.as_ref()).collect();
                assert!(width(&text) <= max.max(2), "{max}: {text}");
            }
        }
    }

    /// The text under each link of `body` at `max` columns, with its row and target.
    fn linked(body: &str, max: usize) -> Vec<(usize, String, String)> {
        let (rows, links) = rows(body, max);
        links
            .into_iter()
            .map(|link| {
                let row: String = rows[link.row].iter().map(|s| s.content.as_ref()).collect();
                let mut col = 0;
                let mut under = String::new();
                for c in row.chars() {
                    if (link.col..link.col + link.width).contains(&col) {
                        under.push(c);
                    }
                    col += width(c.encode_utf8(&mut [0; 4]));
                }
                (link.row, under, link.target)
            })
            .collect()
    }

    #[test]
    fn links_are_underlined_and_say_where_they_are() {
        let body = "The plan is in [the pull request](https://example.com/pull/12). See also\n\
                    > https://example.com/numbers for the *numbers*.";
        assert_eq!(
            shown(body, 60),
            [
                "The plan is in [u]the pull request[/]. See also",
                "[d]│ [/][ui]https://example.com/numbers[/][i] for the numbers.[/]"
            ]
        );
        // A link has a colour of its own, apart from code's.
        let (drawn, _) = rows("a [link](https://example.com) and `code`", 60);
        let colour = |text: &str| {
            let span = drawn[0].iter().find(|span| span.content == text).unwrap();
            span.style.fg
        };
        assert_eq!(colour("link"), BLUE.fg);
        assert_eq!(colour("code"), CODE.fg);
        assert_ne!(BLUE.fg, CODE.fg);
        assert_eq!(
            linked(body, 60),
            [
                (
                    0,
                    "the pull request".into(),
                    "https://example.com/pull/12".into()
                ),
                (
                    1,
                    "https://example.com/numbers".into(),
                    "https://example.com/numbers".into()
                ),
            ]
        );
    }

    #[test]
    fn a_wrapped_link_is_one_link_on_each_of_its_rows() {
        let address = "https://example.com/a-long-path/that-wraps";
        assert_eq!(
            linked(&format!("- see {address} now"), 22),
            [
                (1, "https://example.com/".into(), address.into()),
                (2, "a-long-path/that-wra".into(), address.into()),
                (3, "ps".into(), address.into()),
            ]
        );
        // A markdown link's text breaks at its spaces; the space it breaks at is in neither part.
        let target = "https://example.com/pull/12";
        assert_eq!(
            linked(&format!("[the pull request]({target})"), 9),
            [
                (0, "the pull".into(), target.into()),
                (1, "request".into(), target.into()),
            ]
        );
    }

    #[test]
    fn marks_in_an_address_are_its_own_and_code_is_never_a_link() {
        // Without the link these stars and underscores would be read as emphasis and left out.
        let address = "https://example.com/*a*/_b_/c";
        assert_eq!(
            shown(&format!("**at {address}**"), 60),
            [format!("[b]at [/][ub]{address}[/]")]
        );
        assert_eq!(linked(address, 60), [(0, address.into(), address.into())]);
        // A markdown link's text is read for marks.
        assert_eq!(
            shown(
                "[the **plan** in `code`](https://example.com/p) and *more*",
                60
            ),
            ["[u]the [/][ub]plan[/][u] in code[/] and [i]more[/]"]
        );
        assert_eq!(
            shown("[a `tick](https://example.com) and `code`", 60),
            ["[u]a `tick[/] and [c]code[/]"]
        );
        for code in [
            "`https://example.com/a`",
            "```\ncurl https://example.com/a\n```",
            "`[a](https://example.com)`",
        ] {
            assert_eq!(linked(code, 60), [], "{code}");
        }
    }
}
