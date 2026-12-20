//! Text helpers every part shares: wrapping and cutting to a width in terminal columns, elapsed times, sizes,
//! clock times. Pure.

use unicode_width::UnicodeWidthChar;

/// The text with control characters shown as `�`, so nothing a message holds can move the cursor. Tabs become
/// spaces. Newlines are kept for `wrap`.
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\n' { c } else { shown(c) })
        .collect()
}

fn width_of(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Columns `text` takes.
pub fn width(text: &str) -> usize {
    text.chars().map(width_of).sum()
}

/// `text` cut to `max` columns, ending in `…` when cut.
/// One line: control characters shown as in `clean`, and newlines as spaces.
pub fn fit(text: &str, max: usize) -> String {
    let text = &clean(text).replace('\n', " ");
    if width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = width_of(c);
        if used + w > max - 1 {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

/// `text` (cleaned) broken into rows of at most `max` columns: at spaces where it can, inside a word where it
/// must. Newlines start a row. Always at least one row.
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = Vec::new();
    for line in clean(text).split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for word in line.split(' ') {
            let w = width(word);
            if used > 0 && used + 1 + w <= max {
                row.push(' ');
                row.push_str(word);
                used += 1 + w;
                continue;
            }
            if used > 0 {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            for c in word.chars() {
                let cw = width_of(c);
                if used + cw > max && used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                row.push(c);
                used += cw;
            }
        }
        rows.push(row);
    }
    rows
}

/// A character as the chat shows it: a tab as a space, any other control character as `�`.
pub fn shown(c: char) -> char {
    match c {
        '\t' => ' ',
        c if c.is_control() => '\u{fffd}',
        c => c,
    }
}

/// One line of a draft broken into rows of at most `max` columns, each given as the bytes of the line it holds: at
/// a space where it can, inside a word where it must. The space a row breaks at is in no row. Always one row.
pub fn wrap_ranges(line: &str, max: usize) -> Vec<(usize, usize)> {
    let max = max.max(1);
    let cols = |text: &str| text.chars().map(|c| width_of(shown(c))).sum::<usize>();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut rows = Vec::new();
    let (mut start, mut used, mut space) = (0, 0, None);
    let mut next = 0;
    while let Some(&(at, c)) = chars.get(next) {
        let w = width_of(shown(c));
        if used + w > max && used > 0 {
            match (c, space) {
                (' ', _) => {
                    rows.push((start, at));
                    (start, used, space) = (at + 1, 0, None);
                    next += 1;
                }
                (_, Some(broke)) => {
                    rows.push((start, broke));
                    let next = broke + 1;
                    (start, used, space) = (next, line.get(next..at).map_or(0, cols), None);
                }
                (_, None) => {
                    rows.push((start, at));
                    (start, used) = (at, 0);
                }
            }
            continue;
        }
        if c == ' ' {
            space = Some(at);
        }
        used += w;
        next += 1;
    }
    rows.push((start, line.len()));
    rows
}

/// A message's text broken into rows of at most `max` columns, keeping its shape: a line's leading spaces stay, and
/// a list item (`- `, `* `, `1. `) that wraps continues under its own text.
pub fn wrap_body(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut rows = Vec::new();
    for line in clean(text).split('\n') {
        let rest = line.trim_start_matches(' ');
        let lead = line.len() - rest.len();
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let mark = if rest.starts_with("- ") || rest.starts_with("* ") {
            2
        } else if digits > 0
            && rest
                .get(digits..)
                .is_some_and(|suffix| suffix.starts_with(". "))
        {
            digits + 2
        } else {
            0
        };
        // Deep indents give way before the text has no room left.
        let lead = lead.min(max / 2);
        let hang = if lead + mark <= max / 2 {
            lead + mark
        } else {
            lead
        };
        let (marker, body) = if hang == lead + mark {
            rest.split_at_checked(mark).unwrap_or(("", rest))
        } else {
            ("", rest)
        };
        for (i, row) in wrap(body, max - hang).into_iter().enumerate() {
            rows.push(if i == 0 {
                format!("{}{marker}{row}", " ".repeat(lead))
            } else {
                format!("{}{row}", " ".repeat(hang))
            });
        }
    }
    rows
}

/// `45s`, `2m`, `1h3m`.
pub fn elapsed(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h{}m", s / 3600, (s % 3600) / 60),
    }
}

/// `1:52`: minutes and seconds left.
pub fn countdown(ms: u64) -> String {
    let s = ms.div_ceil(1000);
    format!("{}:{:02}", s / 60, s % 60)
}

/// `120 B`, `2.0 KB`, `1.3 MB`.
pub fn size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// The local wall-clock time of `ms` since the epoch, `20:41`; `--:--` if the time zone cannot be read.
pub fn clock(ms: u64) -> String {
    local_time(ms).map_or_else(|| "--:--".into(), |t| t.strftime("%H:%M").to_string())
}

pub fn local_time(ms: u64) -> Option<jiff::Zoned> {
    let stamp = jiff::Timestamp::from_millisecond(i64::try_from(ms).ok()?).ok()?;
    #[cfg(test)]
    if REPLAY_NOW.get().is_some() {
        return Some(stamp.to_zoned(jiff::tz::TimeZone::UTC));
    }
    Some(stamp.to_zoned(jiff::tz::TimeZone::system()))
}

// A replay owns its clock and zone without changing either for other tests in this process.
#[cfg(test)]
thread_local! { pub(super) static REPLAY_NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }; }

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    #[cfg(test)]
    if let Some(now) = REPLAY_NOW.get() {
        return now;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// "1 message", "2 messages".
pub fn messages(n: usize) -> String {
    match n {
        1 => "1 message".to_owned(),
        n => format!("{n} messages"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drafts_rows_say_where_they_are_in_the_line() {
        fn rows(line: &str, max: usize) -> Vec<&str> {
            wrap_ranges(line, max)
                .into_iter()
                .map(|(from, to)| line.get(from..to).unwrap())
                .collect()
        }
        assert_eq!(rows("", 5), [""]);
        assert_eq!(rows("one two three", 7), ["one two", "three"]);
        // The space a row breaks at is in neither row; a word too long for a row is cut.
        assert_eq!(wrap_ranges("one two three", 7), [(0, 7), (8, 13)]);
        assert_eq!(rows("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        // A space typed at the end of a full row starts the next row, empty.
        assert_eq!(rows("abcd ", 4), ["abcd", ""]);
        assert_eq!(rows("  two  spaces", 8), ["  two ", "spaces"]);
        for max in 1..12 {
            for row in rows("some words, a_very_long_one and ünïcödé", max) {
                assert!(width(row) <= max, "{row:?} at {max}");
            }
        }
    }

    #[test]
    fn wrap_breaks_at_spaces_then_inside_words() {
        assert_eq!(wrap("look at PR 12", 7), ["look at", "PR 12"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
        assert_eq!(wrap("", 10), [""]);
        assert_eq!(wrap("x y", 0), ["x", "y"]);
        // Wide characters count two columns.
        assert_eq!(wrap("日本語", 4), ["日本", "語"]);
        for row in wrap(
            "The column order differs from the ADR. I'll rewrite it.",
            30,
        ) {
            assert!(width(&row) <= 30, "{row}");
        }
    }

    #[test]
    fn a_message_keeps_its_indents_and_hangs_its_list_items() {
        assert_eq!(
            wrap_body(
                "- one two three four\n  - nested item here\n    let x = 1;\n12. twelve and more",
                12
            ),
            [
                "- one two",
                "  three four",
                "  - nested",
                "    item",
                "    here",
                "    let x =",
                "    1;",
                "12. twelve",
                "    and more"
            ]
        );
        assert_eq!(wrap_body("plain text here", 10), ["plain text", "here"]);
        assert_eq!(wrap_body("a\n\nb", 10), ["a", "", "b"]);
        // An indent deeper than half the width gives way.
        for row in wrap_body("                    - far too deep to keep", 10) {
            assert!(width(&row) <= 10, "{row}");
        }
    }

    #[test]
    fn control_characters_cannot_reach_the_terminal() {
        assert_eq!(clean("a\x1b[2Jb\tc\nd"), "a\u{fffd}[2Jb c\nd");
        assert_eq!(wrap("a\x1bb", 10), ["a\u{fffd}b"]);
        // Single-line fields from the daemon (labels, ids, models, errors) are cleaned too.
        assert_eq!(
            fit("Edit \x1b]0;x\x07a\nb", 40),
            "Edit \u{fffd}]0;x\u{fffd}a b"
        );
        assert_eq!(fit("\x1b[2Jlong label", 6), "\u{fffd}[2Jl…");
    }

    #[test]
    fn fit_cuts_with_an_ellipsis() {
        assert_eq!(fit("Edit 0042_migration.sql", 12), "Edit 0042_m…");
        assert_eq!(fit("short", 12), "short");
        assert_eq!(fit("abc", 0), "");
        assert_eq!(fit("abc", 1), "…");
    }

    #[test]
    fn times_and_sizes() {
        assert_eq!(elapsed(45_000), "45s");
        assert_eq!(elapsed(120_000), "2m");
        assert_eq!(elapsed(3_780_000), "1h3m");
        assert_eq!(countdown(112_000), "1:52");
        assert_eq!(countdown(1), "0:01");
        assert_eq!(size(120), "120 B");
        assert_eq!(size(2048), "2.0 KB");
        assert_eq!(size(3 * 1_048_576), "3.0 MB");
        assert_eq!(clock(0).len(), 5);
    }
}
