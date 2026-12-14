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
    let timestamp: Timestamp = if plain {
        reset.parse().ok()?
    } else {
        let (datetime, zone) = reset.rsplit_once(' ')?;
        let datetime: civil::DateTime = datetime.parse().ok()?;
        let Some(offset) = reset_offset(zone) else {
            eprintln!("atmd: skipping agy quota row with an unsupported reset time zone");
            return None;
        };
        if datetime.date() == civil::date(1970, 1, 1) {
            // Keep accepting agy's legacy Jan 1 placeholder, even if its local time and label don't resolve to epoch.
            Timestamp::UNIX_EPOCH
        } else {
            offset.to_timestamp(datetime).ok()?
        }
    };
    Some(Window {
        name: format!("{group} {duration}"),
        used_percent: 100.0 - remaining,
        resets_at: (timestamp != Timestamp::UNIX_EPOCH).then_some(timestamp.as_second()),
        binding: false,
    })
}

fn reset_offset(zone: &str) -> Option<tz::Offset> {
    // Fixed offsets, independent of the daemon's zone. Use the North American
    // meanings of EST through PDT; don't guess at labels like IST.
    let hours = match zone {
        "UTC" | "GMT" => 0,
        "BST" | "CET" => 1,
        "CEST" | "EET" => 2,
        "EEST" => 3,
        "EDT" => -4,
        "EST" | "CDT" => -5,
        "CST" | "MDT" => -6,
        "MST" | "PDT" => -7,
        "PST" => -8,
        "JST" => 9,
        "AEST" => 10,
        "AEDT" => 11,
        _ => return numeric_offset(zone),
    };
    Some(tz::offset(hours))
}

fn numeric_offset(zone: &str) -> Option<tz::Offset> {
    let signed = zone
        .strip_prefix("UTC")
        .or_else(|| zone.strip_prefix("GMT"))
        .unwrap_or(zone);
    let (sign, digits) = if let Some(digits) = signed.strip_prefix('+') {
        (1, digits)
    } else {
        (-1, signed.strip_prefix('-')?)
    };
    let (hours, minutes) = match digits.split_once(':') {
        Some(parts) => parts,
        None if digits.len() == 4 => digits.split_at_checked(2)?,
        None => (digits, "00"),
    };
    if !(1..=2).contains(&hours.len())
        || minutes.len() != 2
        || !hours
            .bytes()
            .chain(minutes.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = minutes.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    tz::Offset::from_seconds(sign * (hours * 3_600 + minutes * 60)).ok()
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
    fn decodes_reset_offsets_and_common_zone_abbreviations() {
        for (zone, utc) in [
            ("+0100", "2026-12-12T06:30:00Z"),
            ("UTC+1", "2026-12-12T06:30:00Z"),
            ("GMT+1", "2026-12-12T06:30:00Z"),
            ("GMT-03:30", "2026-12-12T11:00:00Z"),
            ("+0545", "2026-12-12T01:45:00Z"),
            ("-0700", "2026-12-12T14:30:00Z"),
            ("UTC", "2026-12-12T07:30:00Z"),
            ("CET", "2026-12-12T06:30:00Z"),
            ("CEST", "2026-12-12T05:30:00Z"),
            ("EEST", "2026-12-12T04:30:00Z"),
            ("EDT", "2026-12-12T11:30:00Z"),
            ("CST", "2026-12-12T13:30:00Z"),
            ("PST", "2026-12-12T15:30:00Z"),
            ("JST", "2026-12-11T22:30:00Z"),
            ("AEST", "2026-12-11T21:30:00Z"),
            ("AEDT", "2026-12-11T20:30:00Z"),
        ] {
            let row =
                format!("  Gemini Models  Weekly Limit Remaining   99%  2026-12-12 07:30 {zone}");
            let window = parse_row(&row).unwrap_or_else(|| panic!("did not parse {zone}"));
            assert_eq!(window.resets_at, Some(second(utc)), "{zone}");
        }
    }

    #[test]
    fn the_epoch_sentinel_has_no_reset_even_west_of_utc() {
        for reset in [
            "1969-12-31 16:00 PST",
            "1969-12-31 20:30 GMT-03:30",
            "1970-01-01 05:45 +0545",
            "1970-01-01 01:00 BST",
        ] {
            let row = format!("  Claude and GPT models  Five Hour Limit Remaining  100%  {reset}");
            assert_eq!(parse_row(&row).unwrap().resets_at, None, "{reset}");
        }
        let plain =
            "Claude and GPT models\tFive Hour Limit Remaining\t100%\t1969-12-31T16:00:00-08:00";
        assert_eq!(parse_row(plain).unwrap().resets_at, None);
    }

    #[test]
    fn skips_unknown_or_malformed_lines_without_leaking_output() {
        let junk = "Quota:\nprivate account data\n\
                    Gemini Models  Unknown Window  12%  2026-12-12 07:30 GMT\n\
                    Gemini Models  Weekly Limit Remaining  NaN%  2026-12-12 07:30 GMT\n\
                    Gemini Models  Five Hour Limit Remaining  12%  2026-12-12 07:30 XYZ\n\
                    Gemini Models  Five Hour Limit Remaining  12%  2026-12-12 07:30 IST\n\
                    Gemini Models  Five Hour Limit Remaining  12%  2026-12-12 07:30 +0160\n\
                    Gemini Models  Five Hour Limit Remaining  12%  2026-12-12 07:30 UTC++1\n\
                    Gemini Models\tWeekly Limit Remaining\t12%\tnot a timestamp\n\
                    Gemini Models\t\tWeekly Limit Remaining\t12%\t2026-12-12T07:30:00Z";
        assert_eq!(decode(junk).unwrap_err(), UNREADABLE);

        let windows = decode(&format!(
            "{junk}\n  Gemini Models  Weekly Limit Remaining   99.5%  2026-12-12 07:30 BST\n\
             Claude and GPT models  Five Hour Limit Remaining  100%  1970-01-01 00:00 BST"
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
