//! Copying text with the mouse (prototype). A part says which cells of each row it drew are text (a `Cut`); a
//! drag selects from one cell to another in reading order, and the text of the selection is those cells alone:
//! no bar, padding, box or id, and rows the chat wrapped are joined back as the line was written.

use std::io::Write;
use std::process::{Command, Stdio};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

/// How a row's text joins the text of the row above it, when both are copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// A line of its own.
    Line,
    /// The chat wrapped the line above at a space, which it dropped.
    Space,
    /// The chat broke the line above inside a word.
    Tight,
}

/// The text in one drawn row: the columns `from..to`, and how it joins the row above. `from == to` is a row
/// that copies as an empty line (a gap). A row with no cut copies as nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cut {
    pub row: usize,
    pub from: usize,
    pub to: usize,
    pub join: Join,
}

/// A row of the frame last drawn that holds text: its cut and its cells, each by its column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    cut: Cut,
    cells: Vec<(usize, String)>,
}

/// A drag: where the button went down and where the pointer is, as (column, row) of the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
    /// The pointer has moved to another cell since the button went down: a click selects nothing.
    pub dragged: bool,
}

impl Selection {
    /// The first and last cell in reading order, as (row, column).
    fn ends(&self) -> ((usize, usize), (usize, usize)) {
        let a = (self.anchor.1, self.anchor.0);
        let b = (self.head.1, self.head.0);
        (a.min(b), a.max(b))
    }

    /// The columns of `row` inside the selection, last one included; `None` when the row is outside it.
    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let ((top, left), (bottom, right)) = self.ends();
        if !self.dragged || row < top || row > bottom {
            return None;
        }
        let from = if row == top { left } else { 0 };
        let to = if row == bottom { right } else { usize::MAX };
        Some((from, to))
    }
}

/// The text rows of a frame just drawn, as the cuts say where they are.
pub fn snapshot(buffer: &Buffer, cuts: &[Cut]) -> Vec<Row> {
    let area = buffer.area;
    cuts.iter()
        .filter(|cut| cut.row < area.bottom() as usize)
        .map(|cut| {
            let cells = (cut.from..cut.to.min(area.right() as usize))
                .filter_map(|x| {
                    let cell = buffer.cell((x as u16, cut.row as u16))?;
                    // The second cell of a wide character holds nothing of its own.
                    (!cell.symbol().is_empty()).then(|| (x, cell.symbol().to_owned()))
                })
                .collect();
            Row { cut: *cut, cells }
        })
        .collect()
}

/// The text of `selection` in `rows`: wrapped rows joined back, a blank line where a gap row was, and nothing
/// of what is not text.
pub fn text(rows: &[Row], selection: &Selection) -> String {
    let mut out = String::new();
    let mut first = true;
    for row in rows {
        let Some((from, to)) = selection.columns(row.cut.row) else {
            continue;
        };
        let piece: String = row
            .cells
            .iter()
            .filter(|(x, _)| (from..=to).contains(x))
            .map(|(_, symbol)| symbol.as_str())
            .collect();
        // Spaces at a row's end are padding, unless the line was broken inside a word right after them.
        if row.cut.join != Join::Tight {
            out.truncate(out.trim_end_matches(' ').len());
        }
        if !first {
            match row.cut.join {
                Join::Line => out.push('\n'),
                Join::Space => out.push(' '),
                Join::Tight => {}
            }
        }
        first = false;
        out.push_str(&piece);
    }
    // Gap rows at either end of the drag are not part of what he meant.
    out.trim_end_matches(' ').trim_matches('\n').to_owned()
}

/// Shows the selection: its text cells reversed, so what is lit is what is copied.
pub fn paint(buffer: &mut Buffer, rows: &[Row], selection: &Selection) {
    for row in rows {
        let Some((from, to)) = selection.columns(row.cut.row) else {
            continue;
        };
        for (x, _) in row.cells.iter().filter(|(x, _)| (from..=to).contains(x)) {
            if let Some(cell) = buffer.cell_mut((*x as u16, row.cut.row as u16)) {
                cell.modifier.toggle(Modifier::REVERSED);
            }
        }
    }
}

/// Puts `text` on the clipboard, off the drawing thread, by each way there is from here:
/// - in tmux, tmux is given the text as a buffer and passes it to the terminal of whoever is looking at it.
///   That is the terminal he sits at, over ssh too, and it takes no setting of his: tmux lets itself tell the
///   terminal even where it lets no program in a pane do so;
/// - with a display on this machine, the display's own program (`wl-copy`, or `xclip` under X11).
///
/// `asked` says the terminal was already asked directly (outside tmux, see [`osc52`]). Fails only when no way
/// worked.
pub fn to_clipboard(text: &str, asked: bool) -> Result<(), String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    clipboard_with(text, asked, set, |program| Command::new(program))
}

fn clipboard_with(
    text: &str,
    asked: bool,
    set: impl Fn(&str) -> bool,
    command: impl Fn(&str) -> Command,
) -> Result<(), String> {
    let send = |program, args: &[&str]| hand(program, args, text, &command);
    let mut ways = Vec::new();
    if set("TMUX") {
        ways.push(send("tmux", &["load-buffer", "-w", "-"]));
    }
    if set("WAYLAND_DISPLAY") {
        ways.push(send("wl-copy", &[]));
    } else if set("DISPLAY") {
        ways.push(send("xclip", &["-selection", "clipboard", "-i"]));
    }
    if asked || ways.iter().any(Result::is_ok) {
        return Ok(());
    }
    match ways.into_iter().next() {
        Some(failed) => failed,
        None => Err("no way to the clipboard from here".to_owned()),
    }
}

/// Runs `program` with `text` as its input.
fn hand(
    program: &str,
    args: &[&str],
    text: &str,
    command: &impl Fn(&str) -> Command,
) -> Result<(), String> {
    if cfg!(test) {
        return Err(format!(
            "cannot run {program}: clipboard programs are disabled in tests"
        ));
    }
    // The display's programs stay behind to hand the text over: they must not hold this part's terminal.
    let mut child = command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("{program} is not installed: it writes the clipboard")
            }
            _ => format!("cannot run {program}: {e}"),
        })?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    let status = child
        .wait()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    match (written, status.success()) {
        (Ok(()), true) => Ok(()),
        _ => Err(format!("{program} could not take the text")),
    }
}

/// Outside tmux: what to write to the terminal so that it puts `text` on its clipboard (OSC 52). A terminal
/// that does not know it shows nothing. `None` inside tmux, which does not pass this on from a pane unless set
/// to; there tmux itself is asked, in [`to_clipboard`].
pub fn osc52(text: &str) -> Option<String> {
    let in_tmux = std::env::var_os("TMUX").is_some_and(|value| !value.is_empty());
    (!in_tmux).then(|| format!("\x1b]52;c;{}\x07", base64(text.as_bytes())))
}

fn base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// What the last row says of a copy.
pub fn copied(text: &str) -> String {
    match text.lines().count() {
        0 | 1 => format!("copied {} characters", text.chars().count()),
        lines => format!("copied {lines} lines"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn frame(lines: &[&str]) -> Buffer {
        let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as u16;
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16));
        for (y, line) in lines.iter().enumerate() {
            buffer.set_string(0, y as u16, line, ratatui::style::Style::new());
        }
        buffer
    }

    fn cut(row: usize, from: usize, to: usize, join: Join) -> Cut {
        Cut {
            row,
            from,
            to,
            join,
        }
    }

    fn drag(anchor: (usize, usize), head: (usize, usize)) -> Selection {
        Selection {
            anchor,
            head,
            dragged: true,
        }
    }

    #[test]
    fn a_selection_copies_the_text_cells_and_joins_wrapped_rows() {
        let buffer = frame(&[
            "  ▎ chief  17:55        m31  ",
            "  ▎ run the tests with cargo ",
            "  ▎ test -p store migratio   ",
            "  ▎ n                        ",
            "                             ",
            "  ▎ @me  17:57          m33  ",
            "  ▎ ok                       ",
        ]);
        let cuts = [
            cut(0, 4, 16, Join::Line),
            cut(1, 4, 28, Join::Line),
            cut(2, 4, 26, Join::Space),
            cut(3, 4, 5, Join::Tight),
            cut(4, 0, 0, Join::Line),
            cut(5, 4, 14, Join::Line),
            cut(6, 4, 6, Join::Line),
        ];
        let rows = snapshot(&buffer, &cuts);
        // The whole frame, dragged from its first cell to its last: no bar, no id, the wrap undone.
        assert_eq!(
            text(&rows, &drag((0, 0), (28, 6))),
            "chief  17:55\nrun the tests with cargo test -p store migration\n\n@me  17:57\nok"
        );
        // Dragged upwards, from the middle of one row to the middle of another.
        assert_eq!(
            text(&rows, &drag((9, 2), (8, 1))),
            "the tests with cargo test -"
        );
        // A line broken inside a word right after a space keeps that space; padding at a row's end goes.
        let broken = frame(&["  ▎ git log   ", "  ▎ --oneline ", "  ▎ a  b      "]);
        let cuts = [
            cut(0, 4, 12, Join::Line),
            cut(1, 4, 13, Join::Tight),
            cut(2, 4, 14, Join::Line),
        ];
        assert_eq!(
            text(&snapshot(&broken, &cuts), &drag((0, 0), (13, 2))),
            "git log --oneline\na  b"
        );
        // A gap at the end of the drag is left out, and a click selects nothing.
        assert_eq!(text(&rows, &drag((0, 3), (5, 4))), "n");
        let click = Selection {
            anchor: (5, 1),
            head: (5, 1),
            dragged: false,
        };
        assert_eq!(text(&rows, &click), "");
    }

    #[test]
    fn the_selection_is_shown_on_text_cells_only() {
        let mut buffer = frame(&["  ▎ hello there  m1 "]);
        let rows = snapshot(&buffer, &[cut(0, 4, 15, Join::Line)]);
        paint(&mut buffer, &rows, &drag((0, 0), (8, 0)));
        let lit: Vec<u16> = (0..buffer.area.width)
            .filter(|x| {
                buffer
                    .cell((*x, 0))
                    .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
            })
            .collect();
        assert_eq!(lit, [4, 5, 6, 7, 8]);
    }

    #[test]
    fn clipboard_programs_are_refused_in_tests() {
        for (tmux, display, first) in [
            (true, "WAYLAND_DISPLAY", "tmux"),
            (true, "DISPLAY", "tmux"),
            (false, "WAYLAND_DISPLAY", "wl-copy"),
            (false, "DISPLAY", "xclip"),
        ] {
            let set = |name: &str| name == display || tmux && name == "TMUX";
            // Fail before even constructing a command if the clipboard guard regresses.
            let command = |program: &str| panic!("test tried to run clipboard program {program}");
            assert_eq!(
                clipboard_with("copied text", false, set, command),
                Err(format!(
                    "cannot run {first}: clipboard programs are disabled in tests"
                ))
            );
        }
    }

    #[test]
    fn base64_for_the_terminal() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("cargo test → ok", "Y2FyZ28gdGVzdCDihpIgb2s="),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn says_how_much_was_copied() {
        assert_eq!(copied("cargo test"), "copied 10 characters");
        assert_eq!(copied("one\ntwo\n\nfour"), "copied 4 lines");
    }
}
