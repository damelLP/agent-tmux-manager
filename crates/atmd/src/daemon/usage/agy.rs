//! Quota for agy's default login, without a model turn.

use super::{
    probe::{Probe, StartError, TIMEOUT},
    Snapshot, Window,
};
use jiff::{civil, tz, Timestamp};
use std::{io, path::Path, process::Command};

const UNREADABLE: &str = "could not read agy usage";

pub(super) fn read(_login: &Path, cwd: &Path) -> Snapshot {
    let mut command = Command::new("agy");
    command.current_dir(cwd).arg("usage");
    let mut probe = match Probe::start(command, TIMEOUT) {
        Ok(probe) => probe,
        Err(StartError::Spawn(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err(UNREADABLE.into()),
    };
    probe.close_input();
    decode(&probe.read_text().map_err(|_| UNREADABLE)?)
}

fn decode(output: &str) -> Snapshot {
    let windows: Vec<_> = output.lines().filter_map(parse_row).collect();
    if windows.is_empty() {
        return Err(UNREADABLE.into());
    }
    Ok(windows)
}

fn parse_row(line: &str) -> Option<Window> {
    let plain = line.contains('\t');
    let mut fields = line
        .split(if plain { "\t" } else { "  " })
        .map(str::trim)
        .filter(|s| plain || !s.is_empty());
    let group = match fields.next()? {
        "Gemini Models" => "Gemini",
        "Claude and GPT models" => "Claude+GPT",
        _ => return None,
    };
    let duration = match fields.next()? {
        "Weekly Limit Remaining" => "7d",
        "Five Hour Limit Remaining" => "5h",
        _ => return None,
    };
    let remaining: f64 = fields.next()?.strip_suffix('%')?.parse().ok()?;
    let reset = fields.next()?;
    if !(0.0..=100.0).contains(&remaining) || fields.next().is_some() {
        return None;
    }
    let resets_at = if plain {
        let timestamp: Timestamp = reset.parse().ok()?;
        (timestamp != Timestamp::UNIX_EPOCH).then_some(timestamp.as_second())
    } else {
        let (datetime, zone) = reset.rsplit_once(' ')?;
        let datetime: civil::DateTime = datetime.parse().ok()?;
        if datetime.date() == civil::date(1970, 1, 1) {
            // agy prints its inactive epoch sentinel in the display zone, sometimes with a DST label.
            None
        } else {
            // Interpret the two known labels explicitly, regardless of the daemon's local zone.
            let offset = match zone {
                "GMT" => tz::offset(0),
                "BST" => tz::offset(1),
                _ => return None,
            };
            Some(offset.to_timestamp(datetime).ok()?.as_second())
        }
    };
    Some(Window {
        name: format!("{group} {duration}"),
        used_percent: 100.0 - remaining,
        resets_at,
        binding: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured live from `agy usage` on 2026-12-06.
    #[test]
    fn decodes_live_quota_table() {
        let windows = decode(include_str!("../../../tests/fixtures/agy-usage.txt")).unwrap();
        let rows: Vec<_> = windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_percent, w.resets_at, w.binding))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "Gemini 7d",
                    1.0,
                    Some(second("2026-12-12T22:07:00Z")),
                    false
                ),
                (
                    "Gemini 5h",
                    2.0,
                    Some(second("2026-12-06T15:15:00Z")),
                    false
                ),
                ("Claude+GPT 7d", 0.0, None, false),
                ("Claude+GPT 5h", 0.0, None, false),
            ]
        );
    }

    // Captured live from `agy usage` without a terminal on 2026-12-07.
    #[test]
    fn decodes_live_plain_quota_rows() {
        let windows = decode(include_str!("../../../tests/fixtures/agy-usage-plain.txt")).unwrap();
        let rows: Vec<_> = windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_percent, w.resets_at, w.binding))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "Gemini 7d",
                    2.0,
                    Some(second("2026-12-12T22:07:22Z")),
                    false
                ),
                (
                    "Gemini 5h",
                    1.0,
                    Some(second("2026-12-07T15:05:12Z")),
                    false
                ),
                ("Claude+GPT 7d", 0.0, None, false),
                ("Claude+GPT 5h", 0.0, None, false),
            ]
        );
    }

    #[test]
    fn skips_unknown_or_malformed_lines_without_leaking_output() {
        let junk = "Quota:\nprivate account data\n\
                    Gemini Models  Unknown Window  12%  2026-12-12 07:30 GMT\n\
                    Gemini Models  Weekly Limit Remaining  NaN%  2026-12-12 07:30 GMT\n\
                    Gemini Models  Five Hour Limit Remaining  12%  2026-12-12 07:30 XYZ\n\
                    Gemini Models\tWeekly Limit Remaining\t12%\tnot a timestamp\n\
                    Gemini Models\t\tWeekly Limit Remaining\t12%\t2026-12-12T07:30:00Z";
        assert_eq!(decode(junk).unwrap_err(), UNREADABLE);

        let windows = decode(&format!(
            "{junk}\n  Gemini Models  Weekly Limit Remaining   99.5%  2026-12-12 07:30 BST\n\
             Claude and GPT models  Five Hour Limit Remaining  100%  1970-01-01 00:00 XYZ"
        ))
        .unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, 0.5);
        assert_eq!(windows[0].resets_at, Some(second("2026-12-12T06:30:00Z")));
        assert_eq!(windows[1].resets_at, None);
    }

    fn second(utc: &str) -> i64 {
        utc.parse::<Timestamp>().unwrap().as_second()
    }
}
