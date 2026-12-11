//! The on-demand subscription usage sheet in Agents.

use super::app::{BOLD, DIM, RED, YELLOW};
use super::text::{fit, width, wrap};
use atm_protocol::UsageRow;
use jiff::{Timestamp, Zoned};
use ratatui::{
    style::Style,
    text::{Line, Span},
};

const INDENT: &str = "  ";
const GAP: &str = "  ";
const PERCENT_COLS: usize = 5; // 100%*
const RESET_COLS: usize = 9; // Fri 09:00
const FIXED_COLS: usize = INDENT.len() + 2 * GAP.len() + PERCENT_COLS + RESET_COLS;
const MIN_BAR: usize = 3;
const MAX_BAR: usize = 24;

#[derive(Default)]
pub(super) enum Usage {
    #[default]
    Idle,
    Reading,
    Answered(Result<Vec<UsageRow>, String>),
}

impl Usage {
    pub fn body(&self, width_: usize, now: &Zoned) -> Vec<Line<'static>> {
        match self {
            Self::Idle | Self::Reading => vec![Line::styled(fit("reading…", width_), DIM)],
            Self::Answered(Ok(usage)) if usage.is_empty() => {
                vec![Line::styled(fit("no usage rows", width_), DIM)]
            }
            Self::Answered(Ok(usage)) => rows(usage, width_, now),
            Self::Answered(Err(why)) => wrap(why, width_)
                .into_iter()
                .map(|row| Line::styled(row, RED))
                .collect(),
        }
    }
}

fn level(percent: f64) -> Style {
    if percent >= 90.0 {
        RED
    } else if percent >= 75.0 {
        YELLOW
    } else {
        Style::default()
    }
}

fn reset_time(at: Option<i64>, now: &Zoned) -> String {
    let Some(at) = at.and_then(|s| Timestamp::from_second(s).ok()) else {
        return "-".into();
    };
    let at = at.to_zoned(now.time_zone().clone());
    let format = if at.date() == now.date() {
        "%H:%M"
    } else {
        "%a %H:%M"
    };
    at.strftime(format).to_string()
}

fn name(row: &UsageRow) -> &str {
    row.window.as_deref().unwrap_or("-")
}

fn rows(usage: &[UsageRow], width_: usize, now: &Zoned) -> Vec<Line<'static>> {
    let name_cols = usage
        .iter()
        .filter(|row| row.error.is_none())
        .map(|row| width(&fit(name(row), width_)))
        .max()
        .unwrap_or(0)
        .min(width_.saturating_sub(FIXED_COLS));
    // Give the window name and both values first claim on the width. Omit a bar too short to read.
    let bar_cols = width_
        .saturating_sub(name_cols + FIXED_COLS + GAP.len())
        .min(MAX_BAR);
    let mut lines = Vec::new();
    // usage returns each login's windows together, in reset order.
    for group in usage.chunk_by(|a, b| a.harness == b.harness && a.login == b.login) {
        let Some(heading) = group.first() else {
            continue;
        };
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        let title = heading.login.as_ref().map_or_else(
            || heading.harness.clone(),
            |login| format!("{} {login}", heading.harness),
        );
        lines.push(Line::styled(fit(&title, width_), BOLD));
        for row in group {
            if let Some(why) = &row.error {
                lines.extend(
                    wrap(why, width_.saturating_sub(INDENT.len()))
                        .into_iter()
                        .map(|wording| {
                            Line::styled(fit(&format!("{INDENT}{wording}"), width_), DIM)
                        }),
                );
            } else {
                lines.push(window(row, width_, name_cols, bar_cols, now));
            }
        }
    }
    lines
}

fn window(
    row: &UsageRow,
    width_: usize,
    name_cols: usize,
    bar_cols: usize,
    now: &Zoned,
) -> Line<'static> {
    // Use whole percentages without rounding a plain or amber value into the next warning level.
    let percent = row
        .used_percent
        .map_or_else(|| "-".into(), |p| format!("{:.0}%", p.floor()));
    let binding = if row.binding { "*" } else { "" };
    let style = row.used_percent.map_or(Style::default(), level);
    let reset = reset_time(row.resets_at, now);
    if name_cols == 0 {
        return Line::styled(
            fit(&format!("{percent}{binding} {reset} {}", name(row)), width_),
            style,
        );
    }

    let name = fit(name(row), name_cols);
    let pad = name_cols.saturating_sub(width(&name));
    let mut spans = vec![Span::raw(format!("{INDENT}{name}{}{GAP}", " ".repeat(pad)))];
    if bar_cols >= MIN_BAR {
        let used = (row.used_percent.unwrap_or(0.0).clamp(0.0, 100.0) * bar_cols as f64 / 100.0)
            .round() as usize;
        spans.extend([
            Span::styled("━".repeat(used), style),
            Span::styled("─".repeat(bar_cols.saturating_sub(used)), DIM),
            Span::raw(GAP),
        ]);
    }
    let value = format!("{}{binding}", fit(&percent, PERCENT_COLS - binding.len()));
    spans.extend([
        Span::styled(format!("{value:>PERCENT_COLS$}"), style),
        Span::styled(format!("{GAP}{reset}"), DIM),
    ]);
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{
        app::{draw, margin, App, Effect, Kind, Mode},
        feed::Update,
        fixtures::{app, key, text},
    };
    use jiff::{tz, Timestamp};
    use ratatui::{backend::TestBackend, crossterm::event::KeyCode, Terminal};

    fn stamp(at: &str) -> Timestamp {
        at.parse().unwrap()
    }

    fn now() -> Zoned {
        stamp("2026-12-10T22:00:00Z").to_zoned(tz::TimeZone::fixed(tz::offset(-4)))
    }

    fn row(login: &str, window: &str, percent: f64, resets: &str, binding: bool) -> UsageRow {
        UsageRow {
            harness: "pi".into(),
            login: Some(login.into()),
            window: Some(window.into()),
            used_percent: Some(percent),
            resets_at: Some(stamp(resets).as_second()),
            binding,
            error: None,
        }
    }

    #[test]
    fn compact_and_wide_usage_keep_amounts_and_reset_times() {
        let login = "~/fixtures/usage/a-long-login-folder";
        let usage = [
            row(
                login,
                "Long rolling window",
                96.0,
                "2026-12-11T13:00:00Z",
                true,
            ),
            row(login, "5h", 38.0, "2026-12-10T18:00:00Z", false),
            row(
                "~/fixtures/other",
                "7d",
                82.0,
                "2026-12-11T02:00:00Z",
                false,
            ),
        ];
        let render = |pane| {
            let inner = pane - 2 * margin(pane);
            let lines = rows(&usage, inner, &now());
            assert!(lines.iter().all(|row| row.width() <= inner));
            lines.iter().map(text).collect::<Vec<_>>()
        };
        let narrow = render(33);
        assert_eq!(
            narrow.iter().filter(|line| line.starts_with("pi ")).count(),
            2
        );
        assert!(narrow[0].ends_with('…'));
        assert!(
            narrow[1].contains("Long")
                && narrow[1].contains("96%*")
                && narrow[1].ends_with("Fri 09:00")
        );
        assert!(
            narrow[2].contains("5h") && narrow[2].contains("38%") && narrow[2].ends_with("14:00")
        );
        assert!(!narrow[1].contains('━'));

        let wide = render(80);
        assert!(wide[0].ends_with(login));
        assert!(
            wide[1].contains("Long rolling window")
                && wide[1].contains("━")
                && wide[1].ends_with("Fri 09:00")
        );
        assert!(wide[2].contains('━') && wide[2].ends_with("14:00"));
    }

    #[test]
    fn level_uses_the_exact_warning_boundaries() {
        assert_eq!(level(0.0), Style::default());
        assert_eq!(level(74.99), Style::default());
        assert_eq!(level(75.0), YELLOW);
        assert_eq!(level(89.99), YELLOW);
        assert_eq!(level(90.0), RED);
        assert_eq!(level(120.0), RED);
    }

    #[test]
    fn resets_use_the_same_local_date_not_the_utc_date() {
        let reset = |at| reset_time(Some(stamp(at).as_second()), &now());
        assert_eq!(reset("2026-12-10T18:00:00Z"), "14:00");
        assert_eq!(reset("2026-12-11T02:00:00Z"), "22:00");
        assert_eq!(reset("2026-12-11T13:00:00Z"), "Fri 09:00");
        assert_eq!(reset_time(None, &now()), "-");
        assert_eq!(reset_time(Some(i64::MAX), &now()), "-");
    }

    fn screen(a: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(33, 14)).unwrap();
        terminal.draw(|frame| draw(a, frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(33)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn agents_open_and_refresh_usage_but_other_keys_close_it() {
        let mut a = app(Kind::Agents);
        assert!(a
            .help_body(31)
            .iter()
            .map(text)
            .any(|row| row.starts_with("u ") && row.contains("usage")));
        let press = |a: &mut App, ch| a.key(key(KeyCode::Char(ch)));
        assert_eq!(press(&mut a, 'u'), [Effect::ReadUsage]);
        assert_eq!(a.common.mode, Mode::Usage);
        assert!(screen(&mut a).contains("reading…"));
        assert!(
            press(&mut a, 'r').is_empty(),
            "do not pile up reads while waiting"
        );
        a.update(Update::Usage(Err("not permitted".into())));
        assert!(screen(&mut a).contains("not permitted"));
        assert_eq!(press(&mut a, 'r'), [Effect::ReadUsage]);
        assert!(screen(&mut a).contains("reading…"));
        assert!(
            press(&mut a, 'j').is_empty(),
            "close without also moving the selection"
        );
        assert_eq!(a.common.mode, Mode::Normal);
        a.update(Update::Usage(Ok(vec![row(
            "~/fixtures/login",
            "5h",
            96.0,
            "2026-12-11T13:00:00Z",
            true,
        )])));
        assert_eq!(
            a.common.mode,
            Mode::Normal,
            "a late answer doesn't reopen the overlay"
        );
        assert!(!screen(&mut a).contains("96%"));
        assert_eq!(press(&mut a, 'u'), [Effect::ReadUsage]);
        assert!(
            screen(&mut a).contains("reading…"),
            "opening reads on demand again"
        );

        for kind in [Kind::Talk, Kind::Trace, Kind::Profile] {
            let mut a = app(kind);
            assert!(press(&mut a, 'u').is_empty());
            assert_eq!(a.common.mode, Mode::Normal);
        }
    }

    #[test]
    fn unreadable_logins_are_dim_but_a_failed_request_says_why() {
        let bad = UsageRow {
            harness: "codex".into(),
            login: Some("~/fixtures/unreadable".into()),
            window: None,
            used_percent: None,
            resets_at: None,
            binding: false,
            error: Some("login could not be read".into()),
        };
        let lines = rows(&[bad], 31, &now());
        assert!(text(&lines[0]).contains("~/fixtures/unreadable"));
        assert_eq!(text(&lines[1]).trim(), "login could not be read");
        assert_eq!(lines[1].style, DIM);
        assert_eq!(text(&Usage::Reading.body(31, &now())[0]), "reading…");
        let failed = Usage::Answered(Err("usage request refused".into()));
        assert!(failed
            .body(31, &now())
            .iter()
            .any(|row| text(row).contains("usage request refused")));
    }
}
