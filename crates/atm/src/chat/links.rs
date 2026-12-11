//! Web links in messages: which text is one, and how the terminal is told.
//!
//! The chat draws a link as blue, underlined text. After a frame it writes the link's cells once more with where
//! they go, as a terminal hyperlink (OSC 8). The chat takes no mouse and opens nothing: tmux or the terminal
//! does, with the target it finds under the click.

use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Longest target marked. Terminals drop longer ones.
const MAX_TARGET: usize = 2000;

/// A link's cells on one row: `width` columns from `col`. A link wrapped over two rows is two of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub row: usize,
    pub col: usize,
    pub width: usize,
    pub target: String,
}

/// A link in a line of characters.
pub struct Found {
    /// The characters shown for it.
    pub shown: Range<usize>,
    /// Where the line goes on after it.
    pub next: usize,
    pub target: String,
    /// Shown exactly as written (an address), not read for marks (a markdown link's text).
    pub literal: bool,
}

/// True for a target the chat marks: `http://` or `https://` and then printable ASCII only, so no message can put
/// a terminal command into a mark.
pub fn web(target: &str) -> bool {
    ["http://", "https://"]
        .iter()
        .any(|scheme| target.len() > scheme.len() && target.starts_with(scheme))
        && target.len() <= MAX_TARGET
        && target.bytes().all(|b| b.is_ascii_graphic())
}

/// The links in a line, by the character each starts at: an address written out, or `[text](address)`.
pub fn find(chars: &[char]) -> HashMap<usize, Found> {
    let mut found = HashMap::new();
    let mut at = 0;
    while let Some(&ch) = chars.get(at) {
        let link = if ch == '[' {
            markdown(chars, at)
        } else {
            address(chars, at)
        };
        match link {
            Some(link) => {
                let next = link.next;
                found.insert(at, link);
                at = next;
            }
            None => at += 1,
        }
    }
    found
}

fn starts_with(chars: &[char], text: &str) -> bool {
    chars.len() >= text.len() && chars.iter().zip(text.chars()).all(|(a, b)| *a == b)
}

/// An address written out from `at`: up to a space, without the sentence's punctuation after it or a bracket
/// that closes one opened before it.
pub(crate) fn address(chars: &[char], at: usize) -> Option<Found> {
    let rest = chars.get(at..)?;
    if (!starts_with(rest, "http://") && !starts_with(rest, "https://"))
        || at
            .checked_sub(1)
            .and_then(|i| chars.get(i))
            .is_some_and(|c| c.is_alphanumeric())
    {
        return None;
    }
    let mut end = at;
    let (mut parens, mut brackets) = (0isize, 0isize);
    while let Some(&c) = chars.get(end) {
        // `](` ends a markdown link's text.
        if c.is_whitespace()
            || matches!(c, '<' | '>' | '"' | '`')
            || (c == ']' && chars.get(end + 1) == Some(&'('))
        {
            break;
        }
        // Once an untrimmable character exceeds the limit, no suffix can make this a link.
        if !c.is_ascii_graphic()
            || (end - at >= MAX_TARGET && !trailing_punctuation(c) && !matches!(c, ')' | ']'))
        {
            return None;
        }
        match c {
            '(' => parens += 1,
            ')' => parens -= 1,
            '[' => brackets += 1,
            ']' => brackets -= 1,
            _ => (),
        }
        end += 1;
    }
    // Keep the balances as the suffix shrinks, rather than rescanning it for every closer.
    while let Some(&last) = chars.get(at..end)?.last() {
        match last {
            ')' if parens < 0 => parens += 1,
            ']' if brackets < 0 => brackets += 1,
            c if trailing_punctuation(c) => (),
            _ => break,
        }
        end -= 1;
    }
    if end - at > MAX_TARGET {
        return None;
    }
    let target: String = chars.get(at..end)?.iter().collect();
    web(&target).then_some(Found {
        shown: at..end,
        next: end,
        target,
        literal: true,
    })
}

fn trailing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' | '~' | '\''
    )
}

/// `[text](address)` from the `[` at `at`. Not when the text is itself another address: that link would hide
/// where it goes, so it stays as typed.
fn markdown(chars: &[char], at: usize) -> Option<Found> {
    let text_at = at + 1;
    let rest = chars.get(text_at..)?;
    let close = rest.iter().position(|c| matches!(c, '[' | ']'))?;
    let (shown, [']', '(', address @ ..]) = rest.split_at_checked(close)? else {
        return None;
    };
    let mut depth = 0;
    let mut end = None;
    for (i, &c) in address.iter().enumerate() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                end = Some(i);
                break;
            }
            ')' => depth -= 1,
            c if c.is_whitespace() => return None,
            _ => {}
        }
    }
    let end = end?;
    let target: String = address.get(..end)?.iter().collect();
    let text: String = shown.iter().collect();
    let text = text.trim().to_ascii_lowercase();
    let an_address = ["http://", "https://", "www."]
        .iter()
        .any(|start| text.starts_with(start));
    let same = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
    if !web(&target)
        || text.is_empty()
        || (an_address && !same(&text, &target.to_ascii_lowercase()))
    {
        return None;
    }
    let target_at = text_at + close + 2;
    Some(Found {
        shown: text_at..text_at + close,
        next: target_at + end + 1,
        target,
        literal: false,
    })
}

/// What the terminal was last told about the links on screen.
#[derive(Default)]
pub struct Marks {
    area: Rect,
    written: Vec<u8>,
}

impl Marks {
    /// The bytes that mark `links` in the frame just drawn, or nothing when the terminal has them already.
    ///
    /// A mark stays on a cell until the cell is written again, and a link's cell differs from any other by its
    /// underline. So the frame's own writes take a mark off wherever a link has gone, and these put all of them
    /// on again whenever the links or the size have changed.
    pub fn after(&mut self, frame: &Buffer, links: &[Link]) -> Option<Vec<u8>> {
        let mut marks = Vec::new();
        for link in links.iter().filter(|link| web(&link.target)) {
            let (Ok(x), Ok(y)) = (u16::try_from(link.col), u16::try_from(link.row)) else {
                continue;
            };
            let area = frame.area;
            if y < area.y || y >= area.bottom() || x < area.x {
                continue;
            }
            let end = (link.col + link.width).min(area.right() as usize) as u16;
            // A wide character's second cell is not written.
            let mut cells = Vec::new();
            let mut at = x;
            while at < end {
                let cell = &frame[(at, y)];
                cells.push((at, y, cell));
                at += cell.symbol().width().max(1) as u16;
            }
            // One id for the whole link, so two rows of it are one link, and marking it again adds nothing.
            let mut id = DefaultHasher::new();
            link.target.hash(&mut id);
            let _ = write!(marks, "\x1b]8;id={:x};{}\x1b\\", id.finish(), link.target);
            let _ = CrosstermBackend::new(&mut marks).draw(cells.into_iter());
            marks.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
        if frame.area == self.area && marks == self.written {
            return None;
        }
        self.area = frame.area;
        self.written.clone_from(&marks);
        if marks.is_empty() {
            return None;
        }
        // Keep the cursor where the frame left it.
        Some([b"\x1b7".as_slice(), &marks, b"\x1b8"].concat())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Modifier, Style};

    /// The links of a line as (shown text, target).
    fn found(line: &str) -> Vec<(String, String)> {
        let chars: Vec<char> = line.chars().collect();
        let mut links: Vec<_> = find(&chars).into_iter().collect();
        links.sort_by_key(|(at, _)| *at);
        links
            .into_iter()
            .map(|(_, link)| (chars[link.shown].iter().collect(), link.target))
            .collect()
    }

    fn pair(shown: &str, target: &str) -> (String, String) {
        (shown.to_owned(), target.to_owned())
    }

    #[test]
    fn an_address_ends_where_the_sentence_goes_on() {
        for (line, address) in [
            (
                "see https://example.com/a?b=1&c=2 for more",
                "https://example.com/a?b=1&c=2",
            ),
            ("It is at https://example.com/a.", "https://example.com/a"),
            ("(as in https://example.com/a)", "https://example.com/a"),
            (
                "https://example.com/wiki/Rust_(language)",
                "https://example.com/wiki/Rust_(language)",
            ),
            ("**https://example.com/a_b**", "https://example.com/a_b"),
            ("<http://example.com/x>, then", "http://example.com/x"),
            ("[see https://example.com/x]", "https://example.com/x"),
        ] {
            assert_eq!(found(line), [pair(address, address)], "{line}");
        }
    }

    #[test]
    fn punctuation_does_not_count_towards_the_address_limit() {
        let url = "https://example.test/wiki/A_(B)[C]";
        let tail = ")].".repeat(MAX_TARGET);
        assert_eq!(found(&format!("{url}{tail}")), [pair(url, url)]);
    }

    #[test]
    fn only_web_addresses_in_printable_ascii_are_links() {
        for line in [
            "file:///etc/passwd and mailto:a@example.com",
            "[the file](file:///etc/passwd)",
            "https:// alone, and nothttps://example.com",
            "https://example.com/日本語",
        ] {
            assert_eq!(found(line), [], "{line}");
        }
        // Not a markdown link: the address in it is shown, and goes to itself.
        for line in [
            "[text](https://example.com/a b)",
            "[](https://example.com/a)",
        ] {
            let address = "https://example.com/a";
            assert_eq!(found(line), [pair(address, address)], "{line}");
        }
        assert!(!web(&format!(
            "https://example.com/{}",
            "a".repeat(MAX_TARGET)
        )));
        assert!(!web("https://example.com/\x1b]8;;"));
    }

    #[test]
    fn a_markdown_link_shows_its_text() {
        assert_eq!(
            found("The plan is in [the pull request](https://example.com/pull/12)."),
            [pair("the pull request", "https://example.com/pull/12")]
        );
        assert_eq!(
            found("[a](https://example.com/x_(y)) and [b](http://example.com)"),
            [
                pair("a", "https://example.com/x_(y)"),
                pair("b", "http://example.com")
            ]
        );
        // Its own address as the text is the same link.
        assert_eq!(
            found("[https://example.com](https://example.com/)"),
            [pair("https://example.com", "https://example.com/")]
        );
    }

    #[test]
    fn a_link_that_hides_where_it_goes_stays_as_typed() {
        assert_eq!(
            found("[https://bank.example](https://evil.example/x)"),
            [
                pair("https://bank.example", "https://bank.example"),
                pair("https://evil.example/x", "https://evil.example/x")
            ]
        );
        assert_eq!(
            found("[www.bank.example](https://evil.example)"),
            [pair("https://evil.example", "https://evil.example")]
        );
    }

    fn frame(rows: &[&str]) -> Buffer {
        let mut frame = Buffer::empty(Rect::new(0, 0, 20, rows.len() as u16));
        for (y, row) in rows.iter().enumerate() {
            frame.set_string(
                0,
                y as u16,
                row,
                Style::new().add_modifier(Modifier::UNDERLINED),
            );
        }
        frame
    }

    fn link(row: usize, col: usize, width: usize, target: &str) -> Link {
        Link {
            row,
            col,
            width,
            target: target.to_owned(),
        }
    }

    #[test]
    fn marks_wrap_the_cells_as_drawn_and_put_the_cursor_back() {
        let frame = frame(&["see the 日本 docs", "now"]);
        let links = [link(0, 4, 8, "https://example.com/docs")];
        let marks = Marks::default().after(&frame, &links).unwrap();
        let marks = String::from_utf8(marks).unwrap();
        let (open, rest) = marks.split_once("https://example.com/docs\x1b\\").unwrap();
        assert!(open.starts_with("\x1b7\x1b]8;id="), "{open:?}");
        let (cells, close) = rest.split_once("\x1b]8;;\x1b\\").unwrap();
        // To the link's first cell (row 1, column 5), underlined, and its text with the wide characters once.
        assert!(cells.starts_with("\x1b[1;5H\x1b[4m"), "{cells:?}");
        assert!(cells.contains("the ") && cells.contains("日") && cells.contains("本"));
        assert!(!cells.contains("docs"));
        assert_eq!(close, "\x1b8");
    }

    #[test]
    fn marks_are_written_once_until_the_links_or_the_size_change() {
        let mut marks = Marks::default();
        let shown = frame(&["a link here", ""]);
        let links = [link(0, 2, 4, "https://example.com/a")];
        assert!(marks.after(&shown, &links).is_some());
        assert!(marks.after(&shown, &links).is_none());
        // The same text now goes elsewhere.
        let other = [link(0, 2, 4, "https://example.com/b")];
        assert!(marks.after(&shown, &other).is_some());
        // Nothing to mark, then the link again.
        assert!(marks.after(&shown, &[]).is_none());
        assert!(marks.after(&shown, &other).is_some());
        // The terminal was cleared for a new size.
        let taller = frame(&["a link here", "", ""]);
        assert!(marks.after(&taller, &other).is_some());
        assert!(marks.after(&taller, &other).is_none());
    }

    #[test]
    fn a_mark_cannot_carry_a_terminal_command() {
        let shown = frame(&["a link here"]);
        let mut marks = Marks::default();
        for target in [
            "https://example.com/\x1b]0;x\x07",
            "file:///etc/passwd",
            "https://a b",
        ] {
            assert!(marks.after(&shown, &[link(0, 2, 4, target)]).is_none());
        }
        // Off the frame.
        assert!(marks
            .after(&shown, &[link(3, 2, 4, "https://example.com")])
            .is_none());
    }
}
