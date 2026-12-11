//! A deliberately small terminal TeX reader. Delimiters are already gone. If any part can't be
//! drawn faithfully, nothing is drawn; Markdown still has the complete source.

use super::{width, BOLD};
use ratatui::style::Style;
use std::iter::Peekable;
use std::str::Chars;

mod grid;
#[cfg(test)]
mod samples;
mod symbols;
#[cfg(test)]
mod tests;

pub(super) type Row = Vec<(char, Style)>;

/// Rows of equal column width, with the row to put beside neighbouring boxes.
pub(super) struct Drawn {
    pub(super) rows: Vec<Row>,
    pub(super) width: usize,
    pub(super) middle: usize,
}

impl Drawn {
    fn line(row: Row) -> Self {
        Self {
            width: columns(&row),
            rows: vec![row],
            middle: 0,
        }
    }

    fn visible(&self) -> bool {
        self.rows.iter().any(row_has_ink)
    }

    pub(super) fn into_line(mut self) -> Option<Row> {
        (self.rows.len() == 1 && self.middle == 0)
            .then(|| self.rows.pop())
            .flatten()
    }
}

fn append_scripts(row: &mut Row, sub: Row, sup: Row) {
    // A raised glyph after a plain subscript looks like that subscript's power: a_bᶜ.
    // Two marked scripts still read as scripts of the base: a_b^Q.
    if sub.first().is_some_and(|&(c, _)| c == '_') && sup.first().is_some_and(|&(c, _)| c != '^') {
        row.extend(sup.into_iter().chain(sub));
    } else {
        row.extend(sub.into_iter().chain(sup));
    }
}

fn ends_in_space(row: &Row) -> bool {
    row.last().is_some_and(|&(c, _)| c == ' ')
}

fn row_has_ink(row: &Row) -> bool {
    row.iter()
        .any(|(c, _)| !c.is_whitespace() && width(c.encode_utf8(&mut [0; 4])) > 0)
}

fn columns(row: &Row) -> usize {
    row.iter()
        .map(|(c, _)| width(c.encode_utf8(&mut [0; 4])))
        .sum()
}

const DEPTH: usize = 32;

pub(super) fn draw(source: &str) -> Option<Drawn> {
    draw_line(&parse(source)?)
}

pub(super) fn draw_display(source: &str, max: usize) -> Option<Drawn> {
    let parsed = parse(source)?;
    let expr = match parsed.as_slice() {
        [atom] if !atom.scripted() => match &atom.node {
            Node::Equation(body) => body,
            _ => &parsed,
        },
        _ => &parsed,
    };
    if expr.iter().any(Atom::has_grid) {
        if let Some(drawn) = grid::display(expr, max, source.len()).filter(Drawn::visible) {
            return Some(drawn);
        }
    }
    draw_line(expr)
}

fn parse(source: &str) -> Option<Vec<Atom>> {
    let mut parser = Parser(Lexer(source.chars().peekable()).peekable());
    let expr = parser.expr(DEPTH, false)?;
    parser.0.next().is_none().then_some(expr)
}

fn draw_line(expr: &[Atom]) -> Option<Drawn> {
    let row = Format::default().expr(expr)?;
    row_has_ink(&row).then(|| Drawn::line(row))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Ord,
    Op,
    ScriptedOp,
    Mod,
    WordBin,
    Bin,
    Sign,
    Rel,
    Open,
    Close,
    Punct,
    Space,
    Grid,
}

use Class::{Bin, Close, Mod, Op, Open, Ord, Punct, Rel, ScriptedOp, Space};

impl Class {
    fn operator(self) -> bool {
        matches!(self, Op | ScriptedOp)
    }
}

#[derive(Clone, Copy)]
struct Mark(Class, char);

impl Mark {
    fn ordinary() -> Self {
        Self(Ord, '\0')
    }

    fn digit(self) -> bool {
        self.1.is_ascii_digit()
    }
}

#[derive(Default)]
struct Scripts {
    sub: Option<Box<Node>>,
    sup: Option<Box<Node>>,
}

struct Atom {
    node: Node,
    scripts: Scripts,
}

impl Atom {
    fn scripted(&self) -> bool {
        self.scripts.sub.is_some() || self.scripts.sup.is_some()
    }

    fn has_grid(&self) -> bool {
        match &self.node {
            Node::Grid(_) => true,
            Node::Group(body, face) if !face.text && !self.scripted() => {
                body.iter().any(Self::has_grid)
            }
            _ => false,
        }
    }

    fn mark(&self) -> Mark {
        let mark = match &self.node {
            Node::Symbol(mark) => {
                // A scripted digit is not part of a thousands separator or a number run.
                if self.scripted() && mark.digit() {
                    Mark::ordinary()
                } else {
                    *mark
                }
            }
            Node::Operator(_) | Node::Name(_) => Mark(Op, '\0'),
            Node::ModOp => Mark(Class::WordBin, '\0'),
            Node::Modulo(_) => Mark(Mod, '\0'),
            Node::Root(root, _) => Mark(Ord, *root),
            _ => Mark::ordinary(),
        };
        if mark.0 == Op && self.scripted() {
            Mark(ScriptedOp, mark.1)
        } else {
            mark
        }
    }
}

#[derive(Default)]
struct Face {
    text: bool,
    bold: bool,
}

enum Node {
    Symbol(Mark),
    Operator(&'static str),
    ModOp,
    Modulo(Vec<Atom>),
    Group(Vec<Atom>, Face),
    Name(Vec<Atom>),
    Fraction(Vec<Atom>, Vec<Atom>),
    Root(char, Vec<Atom>),
    Binomial(Vec<Atom>, Vec<Atom>),
    Accent(char, Box<Node>),
    Grid(grid::Grid),
    Equation(Vec<Atom>),
}

impl Node {
    fn has_script(&self) -> bool {
        let has = |expr: &[Atom]| expr.iter().any(|a| a.scripted() || a.node.has_script());
        match self {
            Self::Group(expr, _) | Self::Name(expr) | Self::Root(_, expr) | Self::Modulo(expr) => {
                has(expr)
            }
            Self::Fraction(a, b) | Self::Binomial(a, b) => has(a) || has(b),
            Self::Accent(_, base) => base.has_script(),
            Self::Grid(grid) => grid.has_script(),
            Self::Equation(expr) => has(expr),
            _ => false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum Lex {
    Char(char),
    Escape(char),
    Command(String),
}

struct Lexer<'a>(Peekable<Chars<'a>>);

impl Iterator for Lexer<'_> {
    type Item = Lex;

    fn next(&mut self) -> Option<Lex> {
        let c = self.0.next()?;
        if c != '\\' {
            return Some(Lex::Char(c));
        }
        // A trailing backslash is an unknown escape, not end of input.
        let mut c = self.0.next().unwrap_or('\0');
        if !c.is_ascii_alphabetic() {
            return Some(Lex::Escape(c));
        }
        let mut name = String::new();
        loop {
            name.push(c);
            let Some(next) = self.0.next_if(char::is_ascii_alphabetic) else {
                return Some(Lex::Command(name));
            };
            c = next;
        }
    }
}

struct Parser<'a>(Peekable<Lexer<'a>>);

impl Parser<'_> {
    fn whites(&mut self) {
        while self
            .0
            .next_if(|t| matches!(t, Lex::Char(c) if c.is_whitespace()))
            .is_some()
        {}
    }

    /// Discard layout hints in math, but not literal text spaces.
    fn ignored(&mut self) -> Option<()> {
        loop {
            self.whites();
            if self.0.next_if_eq(&Lex::Escape('!')).is_some() {
                continue;
            }
            let Some(Lex::Command(name)) = self.0.peek() else {
                return Some(());
            };
            match name.as_str() {
                "left" | "right" => {
                    self.0.next();
                    self.whites();
                    if self.0.next_if_eq(&Lex::Char('.')).is_some() {
                        self.whites();
                        // There is no visible base for a script on an invisible delimiter.
                        if matches!(self.0.peek(), Some(Lex::Char('^' | '_'))) {
                            return None;
                        }
                    }
                }
                "big" | "bigl" | "bigr" | "bigm" | "Big" | "Bigl" | "Bigr" | "Bigm" | "bigg"
                | "biggl" | "biggr" | "biggm" | "Bigg" | "Biggl" | "Biggr" | "Biggm"
                | "displaystyle" | "textstyle" | "limits" | "nolimits" => {
                    self.0.next();
                }
                _ => return Some(()),
            }
        }
    }

    fn named(&mut self, command: &str) -> bool {
        matches!(self.0.peek(), Some(Lex::Command(name)) if name == command)
    }

    fn expr(&mut self, depth: usize, text: bool) -> Option<Vec<Atom>> {
        let mut items = Vec::new();
        loop {
            if !text {
                self.ignored()?;
            }
            if matches!(
                self.0.peek(),
                None | Some(Lex::Char('}' | '&') | Lex::Escape('\\'))
            ) || self.named("end")
            {
                return Some(items);
            }
            let node = self.node(depth, text)?;
            let mut scripts = Scripts::default();
            if !text {
                loop {
                    self.ignored()?;
                    let script = match self.0.peek() {
                        Some(Lex::Char('^')) => &mut scripts.sup,
                        Some(Lex::Char('_')) => &mut scripts.sub,
                        _ => break,
                    };
                    self.0.next();
                    if script.is_some() || matches!(node, Node::Symbol(Mark(Space, _))) {
                        return None;
                    }
                    self.ignored()?;
                    *script = Some(Box::new(self.node(depth.checked_sub(1)?, false)?));
                }
            }
            // An empty TeX group contributes no characters or spacing.
            if !matches!(&node, Node::Group(expr, _) if expr.is_empty())
                || scripts.sub.is_some()
                || scripts.sup.is_some()
            {
                items.push(Atom { node, scripts });
            }
        }
    }

    fn group(&mut self, depth: usize, text: bool) -> Option<Vec<Atom>> {
        if !text {
            self.ignored()?;
        } else {
            self.whites();
        }
        self.0.next_if_eq(&Lex::Char('{'))?;
        self.group_body(depth, text)
    }

    fn group_body(&mut self, depth: usize, text: bool) -> Option<Vec<Atom>> {
        let expr = self.expr(depth.checked_sub(1)?, text)?;
        self.0.next_if_eq(&Lex::Char('}'))?;
        Some(expr)
    }

    fn node(&mut self, depth: usize, text: bool) -> Option<Node> {
        let mark = match self.0.next()? {
            Lex::Char('{') => {
                return Some(Node::Group(
                    self.group_body(depth, text)?,
                    Face { text, bold: false },
                ))
            }
            Lex::Char(c)
                if text
                    && !matches!(c, '}' | '#' | '$' | '%' | '&' | '_' | '^' | '~')
                    && !c.is_control() =>
            {
                Mark(Ord, c)
            }
            Lex::Char(c) if !text => Mark(
                match c {
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '!' | '?' | '/' | '\'' | '|' => Ord,
                    '+' | '-' | '*' => Bin,
                    '=' | '<' | '>' | ':' => Rel,
                    '(' | '[' => Open,
                    ')' | ']' => Close,
                    ',' | ';' => Punct,
                    '~' => Space,
                    _ => return None,
                },
                if c == '~' { ' ' } else { c },
            ),
            Lex::Escape(c) => match c {
                '{' => Mark(Open, c),
                '}' => Mark(Close, c),
                '%' | '$' | '&' | '#' | '_' => Mark(Ord, c),
                ' ' | ',' | ';' | ':' if !text => Mark(Space, ' '),
                ' ' => Mark(Ord, ' '),
                '|' if !text => Mark(Ord, '‖'),
                _ => return None,
            },
            Lex::Command(name) => return self.command(depth, text, &name),
            _ => return None,
        };
        Some(Node::Symbol(mark))
    }

    fn command(&mut self, depth: usize, text: bool, name: &str) -> Option<Node> {
        let face = match name {
            "text" | "textrm" | "textit" | "textbf" => Some(Face {
                text: true,
                bold: name == "textbf",
            }),
            "mathrm" | "mathit" | "mathsf" | "mathtt" | "mathbf" | "boldsymbol" | "bm" if !text => {
                Some(Face {
                    text: false,
                    bold: matches!(name, "mathbf" | "boldsymbol" | "bm"),
                })
            }
            _ => None,
        };
        if let Some(face) = face {
            return Some(Node::Group(self.group(depth, face.text)?, face));
        }
        if text {
            return None;
        }
        Some(match name {
            "frac" | "dfrac" | "tfrac" | "binom" => {
                let a = self.group(depth, false)?;
                let b = self.group(depth, false)?;
                if name == "binom" {
                    Node::Binomial(a, b)
                } else {
                    Node::Fraction(a, b)
                }
            }
            "sqrt" => {
                self.ignored()?;
                let root = if self.0.next_if_eq(&Lex::Char('[')).is_some() {
                    self.whites();
                    let root = match self.0.next()? {
                        Lex::Char('3') => '∛',
                        Lex::Char('4') => '∜',
                        _ => return None,
                    };
                    self.whites();
                    self.0.next_if_eq(&Lex::Char(']'))?;
                    root
                } else {
                    '√'
                };
                Node::Root(root, self.group(depth, false)?)
            }
            "hat" | "bar" | "overline" | "tilde" | "vec" | "dot" | "ddot" => {
                self.ignored()?;
                let mark = match name {
                    "hat" => '\u{0302}',
                    "bar" | "overline" => '\u{0304}',
                    "tilde" => '\u{0303}',
                    "vec" => '\u{20d7}',
                    "dot" => '\u{0307}',
                    _ => '\u{0308}',
                };
                Node::Accent(mark, Box::new(self.node(depth.checked_sub(1)?, false)?))
            }
            "operatorname" => Node::Name(self.group(depth, true)?),
            "begin" => self.environment(depth.checked_sub(1)?)?,
            "pmod" => Node::Modulo(self.group(depth, false)?),
            "bmod" => Node::ModOp,
            "mathbb" | "mathcal" => {
                let expr = self.group(depth, false)?;
                let [Atom {
                    node: Node::Symbol(Mark(Ord, letter)),
                    scripts:
                        Scripts {
                            sub: None,
                            sup: None,
                        },
                }] = expr.as_slice()
                else {
                    return None;
                };
                Node::Symbol(Mark(Ord, symbols::capital(*letter, name == "mathbb")?))
            }
            "quad" | "qquad" => Node::Symbol(Mark(Space, ' ')),
            name => symbols::command(name)?,
        })
    }
}

fn sign(before: Option<Mark>, after: Option<Mark>) -> bool {
    before
        .is_none_or(|m| matches!(m.0, Bin | Class::WordBin | Rel | Open | Punct) || m.0.operator())
        || after.is_none_or(|m| matches!(m.0, Rel | Close | Punct))
}

/// Spacing between neighbouring marks. Explicit spaces take priority, including in compact
/// arguments. Keep indices like `a_(i,j)` tight too.
fn gap(before: Option<Mark>, left: Mark, right: Mark, compact: bool, script: bool) -> bool {
    if matches!((left.0, right.0), (Space, _) | (_, Space)) {
        return false;
    }
    if right.0 == Mod
        || left.0 == ScriptedOp
        || matches!(
            (left.0, right.0),
            (Class::WordBin | Class::Grid, _) | (_, Class::WordBin | Class::Grid)
        )
    {
        return true;
    }
    if !compact {
        if left.0 == Rel || right.0 == Rel {
            return !(left.0 == Rel && right.0 == Rel);
        }
        if left.0 == Bin || right.0 == Bin {
            return true;
        }
    }
    (!script
        && left.0 == Punct
        && !(left.1 == ',' && before.is_some_and(Mark::digit) && right.digit()))
        || (matches!(left.0, Ord | Close | Mod) && right.0.operator())
        || (left.0 == Op && (right.0 == Ord || right.0.operator()))
}

fn fraction_edge(neighbour: Option<Mark>, before: bool) -> bool {
    neighbour.is_none_or(|m| {
        matches!(m.0, Rel | Punct | Space)
            || matches!(m.1, '+' | '-' | '±' | '∓')
            || if before {
                m.0 == Open || m.0.operator()
            } else {
                matches!(m.0, Close | Mod)
            }
    })
}

/// Count adjacent atoms, or None for a compound expression. Treat a whole balanced pair of
/// brackets as one, and don't mistake a slash for juxtaposition. This only sets parentheses;
/// it never removes ones the writer provided.
fn atoms(expr: &[Atom]) -> Option<usize> {
    let mut items = expr.iter().peekable();
    let mut count = 0;
    while let Some(mut atom) = items.next() {
        while symbol(atom) == Some('∂') {
            atom = items.next()?;
        }
        match &atom.node {
            Node::Symbol(Mark(Open, open)) => {
                let mut brackets = vec![closing(*open)?];
                for atom in items.by_ref() {
                    match atom.node {
                        Node::Symbol(Mark(Open, c)) => brackets.push(closing(c)?),
                        Node::Symbol(Mark(Close, c)) => {
                            if brackets.pop()? != c {
                                return None;
                            }
                            if brackets.is_empty() {
                                break;
                            }
                        }
                        _ => (),
                    }
                }
                if !brackets.is_empty() {
                    return None;
                }
            }
            Node::Symbol(Mark(Ord, c)) if c.is_ascii_digit() => {
                if !atom.scripted() {
                    while items
                        .next_if(|a| symbol(a).is_some_and(|c| c.is_ascii_digit()))
                        .is_some()
                    {}
                    while items.next_if(|a| symbol(a) == Some(',')).is_some() {
                        for _ in 0..3 {
                            items.next_if(|a| symbol(a).is_some_and(|c| c.is_ascii_digit()))?;
                        }
                        if items
                            .peek()
                            .is_some_and(|a| symbol(a).is_some_and(|c| c.is_ascii_digit()))
                        {
                            return None;
                        }
                    }
                    if items.next_if(|a| symbol(a) == Some('.')).is_some() {
                        items.next_if(|a| symbol(a).is_some_and(|c| c.is_ascii_digit()))?;
                        while items
                            .next_if(|a| symbol(a).is_some_and(|c| c.is_ascii_digit()))
                            .is_some()
                        {}
                    }
                }
            }
            Node::Symbol(Mark(Ord, c)) if !matches!(c, '/' | '.') => (),
            Node::Root(..) | Node::Binomial(..) | Node::Accent(..) => (),
            Node::Grid(ref grid) if !grid.bare() => (),
            Node::Group(inner, Face { text: false, .. }) if atoms(inner) == Some(1) => (),
            _ => return None,
        }
        while items.next_if(|atom| symbol(atom) == Some('\'')).is_some() {}
        count += 1;
    }
    Some(count)
}

/// Does a power still appear at the outside of this radicand, rather than inside an existing
/// bracket pair or an already grouped script? `√x²` would give that power to the whole root.
fn exposed_superscript(expr: &[Atom]) -> bool {
    let mut inside = 0usize;
    for atom in expr {
        if matches!(atom.node, Node::Symbol(Mark(Close, _))) {
            inside = inside.saturating_sub(1);
        }
        if inside == 0
            && (atom.scripts.sup.is_some()
                || matches!(&atom.node, Node::Group(inner, face) if !face.text && !atom.scripted() && exposed_superscript(inner)))
        {
            return true;
        }
        if matches!(atom.node, Node::Symbol(Mark(Open, _))) {
            inside += 1;
        }
    }
    false
}

fn symbol(atom: &Atom) -> Option<char> {
    match atom.node {
        Node::Symbol(Mark(_, c)) if !atom.scripted() => Some(c),
        _ => None,
    }
}

fn closing(c: char) -> Option<char> {
    Some(match c {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '⟨' => '⟩',
        '⌊' => '⌋',
        '⌈' => '⌉',
        _ => return None,
    })
}

fn begins_with_d(expr: &[Atom]) -> bool {
    matches!(
        expr.first().map(|a| &a.node),
        Some(Node::Symbol(Mark(Ord, 'd')))
    )
}

#[derive(Clone, Copy, Default)]
struct Format {
    compact: bool,
    in_script: bool,
    text: bool,
    style: Style,
}

impl Format {
    fn compact(self) -> Self {
        Self {
            compact: true,
            ..self
        }
    }

    fn group(self, face: &Face) -> Self {
        Self {
            text: face.text,
            style: if face.bold {
                self.style.patch(BOLD)
            } else {
                self.style
            },
            ..self
        }
    }

    fn string(self, text: &str) -> Row {
        text.chars().map(|c| (c, self.style)).collect()
    }

    fn parens(self, row: Row) -> Row {
        std::iter::once(('(', self.style))
            .chain(row)
            .chain(std::iter::once((')', self.style)))
            .collect()
    }

    /// A group without a script is transparent to spacing and fraction adjacency, even when
    /// its contents are bold. A text group instead keeps its own spaces and acts as one atom.
    fn flatten<'a>(self, expr: &'a [Atom], stacked: bool, out: &mut Vec<(Mark, &'a Atom, Self)>) {
        for atom in expr {
            if let Node::Group(inner, face) = &atom.node {
                if !atom.scripted() && face.text == self.text {
                    self.group(face).flatten(inner, stacked, out);
                    continue;
                }
            }
            let mark = if stacked && matches!(atom.node, Node::Grid(..)) {
                Mark(Class::Grid, '\0')
            } else {
                atom.mark()
            };
            if mark.0 == Space && out.last().is_none_or(|(m, ..)| m.0 == Space) {
                continue;
            }
            out.push((mark, atom, self));
        }
    }

    fn expr(self, expr: &[Atom]) -> Option<Row> {
        self.cell(expr, false)
    }

    fn cell(self, expr: &[Atom], continued: bool) -> Option<Row> {
        let mut row = Vec::new();
        self.arrange(
            expr,
            false,
            continued,
            |format, atom, space, left, right| {
                let piece = format.atom(atom, left, right)?;
                if space && !ends_in_space(&row) && !piece.first().is_some_and(|&(c, _)| c == ' ') {
                    row.push((' ', self.style));
                }
                row.extend(piece);
                Some(())
            },
        )?;
        Some(row)
    }

    fn arrange(
        self,
        expr: &[Atom],
        stacked: bool,
        continued: bool,
        mut append: impl FnMut(Self, &Atom, bool, Option<Mark>, Option<Mark>) -> Option<()>,
    ) -> Option<()> {
        let mut flat = Vec::new();
        self.flatten(expr, stacked, &mut flat);
        if flat.last().is_some_and(|(m, ..)| m.0 == Space) {
            flat.pop();
        }
        let (mut previous, mut left, mut operand) = (None, None, continued.then(Mark::ordinary));
        for (i, &(raw, atom, format)) in flat.iter().enumerate() {
            let mut ahead = flat.get(i + 1..)?.iter();
            let right = ahead.next().map(|&(m, ..)| m);
            // Flatten coalesces all whitespace runs, so at most one item to skip.
            let next_operand = if right.is_some_and(|m| m.0 == Space) {
                ahead.next().map(|&(m, ..)| m)
            } else {
                right
            };
            let mark = if raw.0 == Bin && sign(operand, next_operand) {
                Mark(Class::Sign, raw.1)
            } else {
                raw
            };
            let space = !self.text
                && left.is_some_and(|m| gap(previous, m, mark, self.compact, self.in_script));
            append(format, atom, space, left, right)?;
            (previous, left) = (left, Some(mark));
            if raw.0 != Space {
                operand = Some(raw);
            }
        }
        Some(())
    }

    fn atom(self, atom: &Atom, before: Option<Mark>, after: Option<Mark>) -> Option<Row> {
        let scripted = atom.scripted();
        let (sub, sup) = (&atom.scripts.sub, &atom.scripts.sup);
        let mut row = self.node(&atom.node, before, after, scripted)?;
        if scripted && row.is_empty() {
            return None;
        }
        match (sub, sup) {
            (Some(sub), Some(sup)) => {
                append_scripts(&mut row, self.script(sub, false)?, self.script(sup, true)?)
            }
            (Some(sub), None) => row.extend(self.script(sub, false)?),
            (None, Some(sup)) => row.extend(self.script(sup, true)?),
            (None, None) => (),
        }
        Some(row)
    }

    fn node(
        self,
        node: &Node,
        before: Option<Mark>,
        after: Option<Mark>,
        scripted: bool,
    ) -> Option<Row> {
        Some(match node {
            Node::Symbol(Mark(_, c)) => vec![(*c, self.style)],
            Node::Operator(name) => self.string(name),
            Node::ModOp => self.string("mod"),
            Node::Modulo(expr) => {
                let mut row = self.string("mod ");
                row.extend(self.argument(expr)?);
                self.parens(row)
            }
            Node::Name(expr) => {
                let row = Self { text: true, ..self }.expr(expr)?;
                if row.is_empty() {
                    return None;
                }
                row
            }
            Node::Group(expr, face) => {
                if scripted {
                    let row = self.group(face).expr(expr)?;
                    if !row_has_ink(&row) {
                        return None;
                    }
                    let atomic_base = matches!(expr.as_slice(), [a] if !a.scripted() && !matches!(&a.node, Node::Group(..) | Node::Root(..) | Node::Fraction(..)))
                        || matches!(expr.as_slice(), [a, .., b] if matches!(a.node, Node::Symbol(Mark(Open, _))) && matches!(b.node, Node::Symbol(Mark(Close, _))) && !b.scripted() && atoms(expr) == Some(1));
                    if atomic_base {
                        row
                    } else {
                        self.parens(row)
                    }
                } else {
                    self.group(face).expr(expr)?
                }
            }
            Node::Fraction(top, bottom) => {
                let numerator = self.compact().argument(top)?;
                let denominator = self.compact().argument(bottom)?;
                let top_atoms = atoms(top);
                let derivative = matches!(top_atoms, Some(1 | 2))
                    && begins_with_d(top)
                    && begins_with_d(bottom)
                    && bottom
                        .split_first()
                        .is_some_and(|(_, tail)| atoms(tail) == Some(1));
                let mut row = if top_atoms.is_some_and(|n| n > 0) {
                    numerator
                } else {
                    self.parens(numerator)
                };
                row.push(('/', self.style));
                row.extend(if atoms(bottom) == Some(1) || derivative {
                    denominator
                } else {
                    self.parens(denominator)
                });
                if scripted || !fraction_edge(before, true) || !fraction_edge(after, false) {
                    self.parens(row)
                } else {
                    row
                }
            }
            Node::Root(root, expr) => {
                let radicand = self.compact().argument(expr)?;
                let mut row = vec![(*root, self.style)];
                row.extend(if atoms(expr) == Some(1) && !exposed_superscript(expr) {
                    radicand
                } else {
                    self.parens(radicand)
                });
                // A following factor or postfix must not read as part of the radicand:
                // e.g. `\sqrt{2}3` is `(√2)3`, never `√23`.
                let touches = after.is_some_and(|m| {
                    matches!(m.0, Ord | Open) && !matches!(m.1, '√' | '∛' | '∜' | '/')
                });
                if scripted || touches {
                    self.parens(row)
                } else {
                    row
                }
            }
            Node::Binomial(top, bottom) => {
                let mut row = self.argument(top)?;
                row.extend(self.string(" choose "));
                row.extend(self.argument(bottom)?);
                self.parens(row)
            }
            Node::Equation(_) => return None,
            Node::Grid(grid) => {
                let row = grid.one_row(self)?;
                let isolated = (before.is_none() && after.is_none())
                    || (before.is_some_and(|m| m.0 == Open) && after.is_some_and(|m| m.0 == Close));
                if grid.bare() && (scripted || !isolated) {
                    self.parens(row)
                } else {
                    row
                }
            }
            Node::Accent(mark, base) => {
                let mut row = self.node(base, None, None, false)?;
                let [(c, style)] = row.as_slice() else {
                    return None;
                };
                if width(c.encode_utf8(&mut [0; 4])) == 0 || c.is_whitespace() {
                    return None;
                }
                row.push((*mark, *style));
                row
            }
        })
    }

    fn argument(self, expr: &[Atom]) -> Option<Row> {
        let row = self.expr(expr)?;
        (!row.is_empty()).then_some(row)
    }

    fn script(self, node: &Node, super_: bool) -> Option<Row> {
        let compact = Self {
            in_script: true,
            ..self.compact()
        };
        let row = compact.node(node, None, None, false)?;
        if row.is_empty() {
            return None;
        }
        if super_ {
            if let &[(c, style)] = row.as_slice() {
                let special = match c {
                    '*' | '′' | '†' => Some(c),
                    '⊤' => Some('ᵀ'),
                    '∘' => Some('°'),
                    _ => None,
                };
                if let Some(c) = special {
                    return Some(vec![(c, style)]);
                }
            }
        }
        // Keep the conventional spelled-out index readable, rather than three modifier letters.
        let max_index = !super_ && row.iter().map(|&(c, _)| c).eq("max".chars());
        if !max_index && !node.has_script() {
            if let Some(mapped) = row
                .iter()
                .map(|&(c, style)| Some((symbols::script(c, super_)?, style)))
                .collect::<Option<Row>>()
            {
                return Some(mapped);
            }
        }
        let mut drawn = vec![(if super_ { '^' } else { '_' }, self.style)];
        drawn.extend(if row.len() == 1 {
            row
        } else {
            self.parens(row)
        });
        Some(drawn)
    }
}
