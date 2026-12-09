//! Delimiter recognition only: no Markdown or TeX is interpreted inside a formula.

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum Math {
    Parentheses,
    Dollar,
    Brackets,
    DisplayDollars,
    Environment(&'static str),
}

impl Math {
    pub(super) fn display(self) -> bool {
        matches!(
            self,
            Self::Brackets | Self::DisplayDollars | Self::Environment(_)
        )
    }

    pub(super) fn display_start(line: &str) -> Option<Self> {
        // Only environments that stand on their own in LaTeX, as in KaTeX's auto-render.
        [
            ("$$", Self::DisplayDollars),
            (r"\[", Self::Brackets),
            (r"\begin{equation}", Self::Environment(r"\end{equation}")),
            (r"\begin{equation*}", Self::Environment(r"\end{equation*}")),
            (r"\begin{align}", Self::Environment(r"\end{align}")),
            (r"\begin{align*}", Self::Environment(r"\end{align*}")),
            (r"\begin{gather}", Self::Environment(r"\end{gather}")),
            (r"\begin{gather*}", Self::Environment(r"\end{gather*}")),
            (r"\begin{alignat}", Self::Environment(r"\end{alignat}")),
            (r"\begin{alignat*}", Self::Environment(r"\end{alignat*}")),
        ]
        .into_iter()
        .find_map(|(open, kind)| line.starts_with(open).then_some(kind))
    }

    pub(super) fn source(self, formula: &str) -> Option<&str> {
        let (open, close) = match self {
            Self::Parentheses => (r"\(", r"\)"),
            Self::Dollar => ("$", "$"),
            Self::Brackets => (r"\[", r"\]"),
            Self::DisplayDollars => ("$$", "$$"),
            Self::Environment(_) => return Some(formula),
        };
        formula.strip_prefix(open)?.strip_suffix(close)
    }

    pub(super) fn display_end(self, line: &str) -> bool {
        let close = match self {
            Self::Brackets => r"\]",
            Self::DisplayDollars => "$$",
            Self::Environment(close) => close,
            _ => return false,
        };
        line.trim_end()
            .strip_suffix(close)
            .is_some_and(|before| before.bytes().rev().take_while(|&c| c == b'\\').count() % 2 == 0)
    }
}

/// Preindex possible closers so repeated unmatched openers don't keep searching the rest of the line.
#[derive(Default)]
pub(super) struct Closers {
    parens: Vec<usize>,
    brackets: Vec<usize>,
    dollars: Vec<usize>,
    doubles: Vec<usize>,
}

impl Closers {
    pub(super) fn new(chars: &[char]) -> Self {
        let mut ends = Self::default();
        let mut chars = chars.iter().copied().enumerate().peekable();
        while let Some((i, c)) = chars.next() {
            let after = chars.peek().map(|&(_, c)| c);
            match (c, after) {
                ('\\', Some('\\' | '$')) => {
                    chars.next();
                }
                ('\\', Some(')')) => ends.parens.push(i),
                ('\\', Some(']')) => ends.brackets.push(i),
                ('$', after) => {
                    ends.dollars.push(i);
                    if after == Some('$') {
                        ends.doubles.push(i);
                    }
                }
                _ => {}
            }
        }
        ends
    }

    /// If a formula starts at `at`, its kind and end (exclusive, including the closing delimiter).
    pub(super) fn formula(&self, chars: &[char], at: usize, limit: usize) -> Option<(Math, usize)> {
        let before = at.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let after = chars.get(at + 1).copied();
        let (kind, len, ends) = match (chars.get(at)?, after) {
            ('\\', Some('(')) => (Math::Parentheses, 2, &self.parens),
            ('\\', Some('[')) => (Math::Brackets, 2, &self.brackets),
            ('$', Some('$')) if before != Some('\\') => (Math::DisplayDollars, 2, &self.doubles),
            ('$', Some(after))
                if !after.is_whitespace()
                    && before.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '\\' | '$')) =>
            {
                (Math::Dollar, 1, &self.dollars)
            }
            _ => return None,
        };
        let start = at + len;
        let &close = ends.get(ends.partition_point(|&i| i < start))?;
        let end = close + len;
        if end > limit {
            return None;
        }
        if matches!(kind, Math::Dollar) {
            let before = close.checked_sub(1).and_then(|i| chars.get(i))?;
            let after = chars.get(end).copied();
            if close == start
                || before.is_whitespace()
                || after.is_some_and(|c| {
                    matches!(c, '$' | '(' | '{')
                        || !(c.is_whitespace()
                            || c.is_ascii_punctuation()
                            || matches!(c, '…' | '’' | '”' | '»' | '—' | '–' | '。' | '、'))
                })
            {
                return None;
            }
        }
        Some((kind, end))
    }
}
