//! Matrices, aligned equations and cases share a grid of one-row TeX cells.

use super::{
    append_scripts, atoms, closing, columns, ends_in_space, symbol, Atom, Drawn, Format, Lex, Node,
    Parser, Row, Scripts,
};
use ratatui::style::Style;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Square,
    Round,
    Bar,
    DoubleBar,
    Bare,
    Align,
    Cases,
}

pub(super) struct Grid {
    frame: Frame,
    rows: Vec<Vec<Vec<Atom>>>,
}

impl Parser<'_> {
    pub(super) fn environment(&mut self, depth: usize) -> Option<Node> {
        let name = self.environment_name()?;
        if matches!(name.as_str(), "equation" | "equation*") {
            let body = self.expr(depth, false)?;
            if !self.named("end") {
                return None;
            }
            self.0.next();
            return (self.environment_name()? == name).then_some(Node::Equation(body));
        }
        let frame = Frame::named(&name)?;
        let (mut rows, mut row) = (Vec::new(), Vec::new());
        loop {
            row.push(self.expr(depth, false)?);
            match self.0.next()? {
                Lex::Char('&') => continue,
                Lex::Escape('\\') => {
                    rows.push(std::mem::take(&mut row));
                    self.whites();
                    if self.named("end") {
                        self.0.next();
                        break;
                    }
                    // No optional row spacing or starred row breaks in this subset.
                    if matches!(self.0.peek(), Some(Lex::Char('[' | '*'))) {
                        return None;
                    }
                }
                Lex::Command(name) if name == "end" => {
                    rows.push(row);
                    break;
                }
                _ => return None,
            }
        }
        (self.environment_name()? == name).then_some(Node::Grid(Grid { frame, rows }))
    }

    fn environment_name(&mut self) -> Option<String> {
        self.whites();
        self.0.next_if_eq(&Lex::Char('{'))?;
        let mut name = String::new();
        while let Some(Lex::Char(c)) = self
            .0
            .next_if(|t| matches!(t, Lex::Char(c) if c.is_ascii_alphabetic()))
        {
            name.push(c);
        }
        if self.0.next_if_eq(&Lex::Char('*')).is_some() {
            name.push('*');
        }
        self.0.next_if_eq(&Lex::Char('}'))?;
        Some(name)
    }
}

impl Frame {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "bmatrix" => Self::Square,
            "pmatrix" => Self::Round,
            "vmatrix" => Self::Bar,
            "Vmatrix" => Self::DoubleBar,
            "matrix" | "smallmatrix" => Self::Bare,
            "align" | "align*" | "aligned" => Self::Align,
            "cases" => Self::Cases,
            _ => return None,
        })
    }

    fn gap_before(self, column: usize) -> usize {
        match (self, column) {
            (_, 0) => 0,
            (Self::Align, c) if c.is_multiple_of(2) => 3,
            (Self::Align, _) => 1,
            _ => 2,
        }
    }

    fn ends(self, n: usize, height: usize) -> Option<(char, char)> {
        Some(match self {
            Self::Square => match (n, height) {
                (_, 1) => ('[', ']'),
                (0, _) => ('┌', '┐'),
                (n, h) if n + 1 == h => ('└', '┘'),
                _ => ('│', '│'),
            },
            Self::Round => match (n, height) {
                (_, 1) => ('(', ')'),
                (0, _) => ('╭', '╮'),
                (n, h) if n + 1 == h => ('╰', '╯'),
                _ => ('│', '│'),
            },
            Self::Bar if height == 1 => ('|', '|'),
            Self::Bar => ('│', '│'),
            Self::DoubleBar if height == 1 => ('‖', '‖'),
            Self::DoubleBar => ('║', '║'),
            Self::Bare | Self::Align | Self::Cases => return None,
        })
    }
}

fn pad(row: &mut Row, count: usize) {
    row.extend(std::iter::repeat_n((' ', Style::new()), count));
}

/// An unbracketed comma or semicolon inside a cell must not be mistaken for the next cell or row.
fn protect_cell(format: Format, row: Row, simple: bool) -> Option<Row> {
    let mut depth = 0usize;
    let mut protect = false;
    for &(c, _) in &row {
        if closing(c).is_some() {
            depth += 1;
        } else if matches!(c, ')' | ']' | '}' | '⟩' | '⌋' | '⌉') {
            depth = depth.checked_sub(1)?;
        } else if depth == 0 && (c == ';' || (!simple && c == ',')) {
            protect = true;
        }
    }
    (depth == 0).then(|| if protect { format.parens(row) } else { row })
}

impl Grid {
    pub(super) fn bare(&self) -> bool {
        self.frame == Frame::Bare
    }

    pub(super) fn has_script(&self) -> bool {
        self.rows
            .iter()
            .flatten()
            .flatten()
            .any(|a| a.scripted() || a.node.has_script())
    }

    pub(super) fn one_row(&self, format: Format) -> Option<Row> {
        if matches!(self.frame, Frame::Align | Frame::Cases) {
            return None;
        }
        let cols = self.rows.iter().map(Vec::len).max()?;
        let simple = self.rows.iter().all(|row| {
            row.len() == cols
                && row.iter().all(|cell| {
                    let unsigned = match cell.split_first() {
                        Some((sign, rest))
                            if symbol(sign).is_some_and(|c| matches!(c, '+' | '-' | '±' | '∓')) =>
                        {
                            rest
                        }
                        _ => cell,
                    };
                    atoms(unsigned) == Some(1)
                })
        });
        let ends = self.frame.ends(0, 1);
        let mut row = Vec::new();
        if let Some((left, _)) = ends {
            row.push((left, format.style));
        }
        for (i, cells) in self.rows.iter().enumerate() {
            if i > 0 {
                row.extend(format.string("; "));
            }
            // Preserve explicit empty cells; don't materialize missing trailing cells in a list.
            for (n, cell) in cells.iter().enumerate() {
                if n > 0 {
                    row.extend(format.string(if simple { " " } else { ", " }));
                }
                row.extend(protect_cell(format, format.expr(cell)?, simple)?);
            }
        }
        if let Some((_, right)) = ends {
            row.push((right, format.style));
        }
        Some(row)
    }

    fn draw(
        &self,
        format: Format,
        scripts: &Scripts,
        max: usize,
        budget: &mut usize,
    ) -> Option<Drawn> {
        let mut widths = Vec::new();
        let mut rows = Vec::new();
        for source in &self.rows {
            let mut cells = Vec::new();
            for (i, expr) in source.iter().enumerate() {
                let row = format.cell(expr, self.frame == Frame::Align && i > 0)?;
                let width = columns(&row);
                if let Some(w) = widths.get_mut(i) {
                    *w = width.max(*w);
                } else {
                    widths.push(width);
                }
                cells.push((row, width));
            }
            rows.push(cells);
        }
        let height = rows.len();
        let mut sub = scripts
            .sub
            .as_ref()
            .map_or_else(|| Some(Vec::new()), |s| format.script(s, false))?;
        let mut sup = scripts
            .sup
            .as_ref()
            .map_or_else(|| Some(Vec::new()), |s| format.script(s, true))?;
        let (sub_width, sup_width) = (columns(&sub), columns(&sup));
        let tail = if height == 1 {
            sub_width + sup_width
        } else {
            sub_width.max(sup_width)
        };
        let frame = match self.frame {
            Frame::Bare | Frame::Align => 0,
            Frame::Cases => 2,
            _ => 4,
        };
        // Without a closing bracket, a script would look attached to the last cell.
        if frame < 4 && tail > 0 {
            return None;
        }
        let width = widths
            .iter()
            .enumerate()
            .map(|(i, w)| self.frame.gap_before(i) + w)
            .sum::<usize>()
            + frame
            + tail;
        if width == 0 || width > max {
            return None;
        }
        // Bound ragged-row expansion before filling in missing cells.
        *budget = budget.checked_sub(width.checked_mul(height)?)?;
        let mut out = Vec::new();
        let middle = (height - 1) / 2;
        for (n, cells) in rows.into_iter().enumerate() {
            let mut line = Vec::new();
            let ends = self.frame.ends(n, height);
            if self.frame == Frame::Cases {
                let brace = match (n, height) {
                    (_, 1) => '{',
                    (0, _) => '╭',
                    (n, h) if n + 1 == h => '╰',
                    (n, _) if n == middle => '┤',
                    _ => '│',
                };
                line.push((brace, format.style));
                pad(&mut line, 1);
            } else if let Some((left, _)) = ends {
                line.push((left, format.style));
                pad(&mut line, 1);
            }
            let mut cells = cells.into_iter();
            for (i, &wide) in widths.iter().enumerate() {
                pad(&mut line, self.frame.gap_before(i));
                if let Some((cell, used)) = cells.next() {
                    let right =
                        self.frame != Frame::Cases && (self.frame != Frame::Align || i % 2 == 0);
                    if right {
                        pad(&mut line, wide - used);
                        line.extend(cell);
                    } else {
                        line.extend(cell);
                        pad(&mut line, wide - used);
                    }
                } else {
                    pad(&mut line, wide);
                }
            }
            if let Some((_, right)) = ends {
                pad(&mut line, 1);
                line.push((right, format.style));
            }
            if height == 1 {
                append_scripts(
                    &mut line,
                    std::mem::take(&mut sub),
                    std::mem::take(&mut sup),
                );
            } else {
                let mut padded = tail;
                if n + 1 == height {
                    line.append(&mut sub);
                    padded -= sub_width;
                }
                if n == 0 {
                    line.append(&mut sup);
                    padded -= sup_width;
                }
                pad(&mut line, padded);
            }
            out.push(line);
        }
        Some(Drawn {
            rows: out,
            width,
            middle,
        })
    }
}

pub(super) fn display(expr: &[Atom], max: usize, source_bytes: usize) -> Option<Drawn> {
    // Padded area can otherwise grow quadratically, e.g. a tall single-column matrix
    // beside a one-row matrix with many columns. Budget both the pieces and their join.
    let area = source_bytes.saturating_mul(8);
    let mut remaining = area;
    let mut row = Vec::new();
    let mut boxes = Vec::new();
    Format::default().arrange(expr, true, false, |format, atom, gap, left, right| {
        if let Node::Grid(grid) = &atom.node {
            if gap && !ends_in_space(&row) {
                pad(&mut row, 1);
            }
            if !row.is_empty() {
                boxes.push(Drawn::line(std::mem::take(&mut row)));
            }
            boxes.push(grid.draw(format, &atom.scripts, max, &mut remaining)?);
        } else {
            let piece = format.atom(atom, left, right)?;
            if gap && !ends_in_space(&row) && !piece.first().is_some_and(|&(c, _)| c == ' ') {
                pad(&mut row, 1);
            }
            row.extend(piece);
        }
        Some(())
    })?;
    if !row.is_empty() {
        boxes.push(Drawn::line(row));
    }
    join(boxes, max, area)
}

fn join(boxes: Vec<Drawn>, max: usize, area: usize) -> Option<Drawn> {
    let middle = boxes.iter().map(|b| b.middle).max()?;
    let below = boxes.iter().map(|b| b.rows.len() - 1 - b.middle).max()?;
    let height = middle + below + 1;
    let width = boxes.iter().map(|b| b.width).sum::<usize>();
    if width > max || width.checked_mul(height)? > area {
        return None;
    }
    let mut rows = vec![Vec::new(); height];
    for b in boxes {
        let top = middle - b.middle;
        let height = b.rows.len();
        let mut source = b.rows.into_iter();
        for (n, row) in rows.iter_mut().enumerate() {
            if (top..top + height).contains(&n) {
                row.extend(source.next()?);
            } else {
                pad(row, b.width);
            }
        }
    }
    Some(Drawn {
        rows,
        width,
        middle,
    })
}
