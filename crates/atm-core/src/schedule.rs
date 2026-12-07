//! When a schedule comes due: the four forms `atm schedule add` takes, the next occasion after an instant, and the
//! plain words a stored schedule is shown in. Pure: the caller looks up the time zone and passes the clock in.
//!
//! A one-off is an instant. A repeat by interval counts from when it was set. A cron repeat is local time in its
//! zone (scheduling design goal 11): a local time that does not exist on the day clocks go forward fires at the
//! next minute that does, and one that happens twice when clocks go back fires on the first only.

use crate::limits::MAX_CRON;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ToSpan};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Text `atm schedule add` cannot read as a time, a duration or a cron expression.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{0}")]
pub struct WhenError(pub String);

/// When a schedule comes due, as stored. Times are milliseconds since the Unix epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// Once, at this instant.
    Once(u64),
    /// Every `ms`, counted from `from` (when it was set): the first occasion is `from + ms`.
    Every { ms: u64, from: u64 },
    /// By a five-field cron expression, in the schedule's zone.
    Cron(String),
}

impl When {
    /// The first occasion after `after`, or `None` if there is none (a one-off already past, or a cron
    /// expression that never matches a real date).
    pub fn next_after(&self, after: u64, tz: &TimeZone) -> Option<u64> {
        match self {
            When::Once(at) => (*at > after).then_some(*at),
            When::Every { ms, from } => {
                let ms = (*ms).max(1);
                let k = after.checked_sub(*from).map_or(0, |since| since / ms);
                k.checked_add(1)?.checked_mul(ms)?.checked_add(*from)
            }
            When::Cron(text) => {
                let cron: Cron = text.parse().ok()?;
                let after = Timestamp::from_millisecond(i64::try_from(after).ok()?).ok()?;
                let next = cron.next_after(after, tz)?;
                u64::try_from(next.as_millisecond()).ok()
            }
        }
    }

    /// A repeat, not a one-off.
    pub fn repeats(&self) -> bool {
        !matches!(self, When::Once(_))
    }

    /// The stored schedule in plain words, without its zone: `every day 07:00`, `once 4 Dec 19:00`,
    /// `every 2 hours`. `now` decides whether a date needs its year.
    pub fn words(&self, tz: &TimeZone, now: u64) -> String {
        match self {
            When::Once(at) => format!("once {}", moment(*at, tz, now)),
            When::Every { ms, .. } => format!("every {}", span_words(*ms)),
            When::Cron(text) => match text.parse::<Cron>() {
                Ok(cron) => cron.words(),
                Err(_) => format!("cron \"{text}\""),
            },
        }
    }
}

/// `at` as a reader sees it in `tz`: `4 Dec 19:00`, with the year when it is not `now`'s.
pub fn moment(at: u64, tz: &TimeZone, now: u64) -> String {
    let zoned = |ms: u64| {
        i64::try_from(ms)
            .ok()
            .and_then(|ms| Timestamp::from_millisecond(ms).ok())
            .map(|t| t.to_zoned(tz.clone()))
    };
    let Some(when) = zoned(at) else {
        return "--".into();
    };
    let this_year = zoned(now).map(|now| now.year());
    if this_year == Some(when.year()) {
        when.strftime("%-d %b %H:%M").to_string()
    } else {
        when.strftime("%-d %b %Y %H:%M").to_string()
    }
}

/// `ms` as a reader says it: `2 hours`, `1 hour 30 minutes`, `90 seconds` is `1 minute 30 seconds`.
pub fn span_words(ms: u64) -> String {
    let mut secs = ms / 1000;
    let mut parts = Vec::new();
    for (size, name) in [
        (86_400, "day"),
        (3_600, "hour"),
        (60, "minute"),
        (1, "second"),
    ] {
        let n = secs / size;
        secs %= size;
        if n > 0 {
            let plural = if n == 1 { "" } else { "s" };
            parts.push(format!("{n} {name}{plural}"));
        }
    }
    if parts.is_empty() {
        format!("{ms} ms")
    } else {
        parts.join(" ")
    }
}

/// A duration as `--in` and `--every` take it: one or more of a number and a unit, `s`, `m`, `h` or `d`, as in
/// `90s`, `5m`, `1h30m`, `2d`. In milliseconds; never zero.
pub fn parse_span(text: &str) -> Result<u64, WhenError> {
    let bad = || {
        WhenError(format!(
            "'{text}' is not a duration: write a number and a unit, s, m, h or d, as in 90s, 5m, 1h30m or 2d"
        ))
    };
    let mut total: u64 = 0;
    let mut number: Option<u64> = None;
    for c in text.trim().chars() {
        if let Some(digit) = c.to_digit(10) {
            let n = number.unwrap_or(0);
            number = Some(
                n.checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(digit)))
                    .ok_or_else(bad)?,
            );
            continue;
        }
        let unit: u64 = match c {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(bad()),
        };
        let n = number.take().ok_or_else(bad)?;
        total = n
            .checked_mul(unit)
            .and_then(|ms| total.checked_add(ms))
            .ok_or_else(bad)?;
    }
    if number.is_some() || total == 0 {
        return Err(bad());
    }
    Ok(total)
}

/// A time as `--at` takes it, read in `tz`: `2026-12-04 19:00`, `2026-12-04T19:00[:SS]`, `19:00` (today in
/// `tz`), or an instant with its offset, `2026-12-04T19:00:00Z`. In milliseconds since the Unix epoch. A local
/// time that does not exist is the next minute that does; one that happens twice is the first.
pub fn parse_at(text: &str, tz: &TimeZone, now: u64) -> Result<u64, WhenError> {
    let text = text.trim();
    let bad = || {
        WhenError(format!(
            "'{text}' is not a time: write 2026-12-04 19:00, 19:00 for today, or 2026-12-04T19:00:00Z"
        ))
    };
    let instant = if let Ok(t) = text.parse::<Timestamp>() {
        t
    } else if let Ok(dt) = text.parse::<DateTime>() {
        resolve(dt, tz).ok_or_else(bad)?
    } else if let Ok(time) = text.parse::<Time>() {
        let today = i64::try_from(now)
            .ok()
            .and_then(|ms| Timestamp::from_millisecond(ms).ok())
            .ok_or_else(bad)?
            .to_zoned(tz.clone())
            .date();
        resolve(today.to_datetime(time), tz).ok_or_else(bad)?
    } else {
        return Err(bad());
    };
    u64::try_from(instant.as_millisecond()).map_err(|_| bad())
}

/// The instant of local time `dt` in `tz`: in a gap, the next minute that exists; in a fold, the first.
fn resolve(mut dt: DateTime, tz: &TimeZone) -> Option<Timestamp> {
    // A gap is never a day long.
    for _ in 0..24 * 60 {
        let ambiguous = tz.to_ambiguous_timestamp(dt);
        match ambiguous.offset() {
            AmbiguousOffset::Gap { .. } => {
                dt = dt.checked_add(1.minute()).ok()?;
                dt = dt.with().second(0).subsec_nanosecond(0).build().ok()?;
            }
            _ => return ambiguous.earlier().ok(),
        }
    }
    None
}

/// A five-field cron expression: minute, hour, day of month, month, day of week. Each field is `*`, a number, a
/// range `a-b`, a list `a,b`, or any of these with a step `/n`. Day of week is 0 to 7, Sunday being 0 and 7. As
/// in cron, when both day fields are restricted a day matching either is a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    /// The expression as written, its fields separated by one space.
    source: String,
    minute: u64,
    hour: u64,
    day: u64,
    month: u64,
    weekday: u64,
    any_day: bool,
    any_weekday: bool,
}

impl FromStr for Cron {
    type Err = WhenError;

    fn from_str(text: &str) -> Result<Cron, WhenError> {
        if text.len() > MAX_CRON {
            return Err(WhenError(format!(
                "a cron expression is at most {MAX_CRON} characters, as in \"0 7 * * 1-5\""
            )));
        }
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            return Err(WhenError(format!(
                "'{text}' is not a cron expression: it needs five fields, minute hour day month weekday, as in \
                 \"0 7 * * *\""
            )));
        };
        let mut weekdays = field(weekday, 0, 7, "day of week")?;
        // 7 is Sunday, as 0 is.
        if bit(weekdays, 7) {
            weekdays = (weekdays | 1) & !(1 << 7);
        }
        Ok(Cron {
            source: fields.join(" "),
            minute: field(minute, 0, 59, "minute")?,
            hour: field(hour, 0, 23, "hour")?,
            day: field(day, 1, 31, "day of month")?,
            month: field(month, 1, 12, "month")?,
            weekday: weekdays,
            any_day: day.starts_with('*'),
            any_weekday: weekday.starts_with('*'),
        })
    }
}

/// One cron field as a set of bits, `lo` to `hi`.
fn field(text: &str, lo: u8, hi: u8, name: &str) -> Result<u64, WhenError> {
    let bad = || {
        WhenError(format!(
            "'{text}' is not a cron {name}: use *, a number from {lo} to {hi}, a range a-b, a list a,b, or a step \
             /n"
        ))
    };
    let number = |s: &str| s.parse::<u8>().map_err(|_| bad());
    let mut set = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(number(step)?)),
            None => (part, None),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (number(a)?, number(b)?)
        } else {
            let n = number(range)?;
            (n, if step.is_some() { hi } else { n })
        };
        let step = step.unwrap_or(1);
        if a < lo || b > hi || a > b || step == 0 {
            return Err(bad());
        }
        for n in (a..=b).step_by(usize::from(step)) {
            set |= 1 << n;
        }
    }
    Ok(set)
}

fn bit(set: u64, n: impl Into<i64>) -> bool {
    u32::try_from(n.into()).is_ok_and(|n| n < 64 && set >> n & 1 == 1)
}

impl Cron {
    fn day_matches(&self, date: Date) -> bool {
        let day = bit(self.day, date.day());
        let weekday = bit(self.weekday, date.weekday().to_sunday_zero_offset());
        if self.any_day || self.any_weekday {
            day && weekday
        } else {
            day || weekday
        }
    }

    /// The first occasion strictly after `after`, in `tz`. `None` if nothing matches within nine years.
    pub fn next_after(&self, after: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        let start = after.to_zoned(tz.clone()).datetime();
        let start = start.with().second(0).subsec_nanosecond(0).build().ok()?;
        let mut at = start.checked_add(1.minute()).ok()?;
        let last_year = start.year().checked_add(9)?;
        while at.year() <= last_year {
            let date = at.date();
            if !bit(self.month, at.month()) {
                at = date
                    .first_of_month()
                    .checked_add(1.month())
                    .ok()?
                    .to_datetime(Time::midnight());
            } else if !self.day_matches(date) {
                at = date.tomorrow().ok()?.to_datetime(Time::midnight());
            } else if !bit(self.hour, at.hour()) {
                let hour = at.with().minute(0).build().ok()?;
                at = hour.checked_add(1.hour()).ok()?;
            } else if !bit(self.minute, at.minute()) {
                at = at.checked_add(1.minute()).ok()?;
            } else {
                // Several local minutes in a gap resolve to the same instant, and a minute in the second pass of
                // a fold resolves to its first pass: only an instant after `after` is an occasion.
                match resolve(at, tz) {
                    Some(instant) if instant > after => return Some(instant),
                    _ => at = at.checked_add(1.minute()).ok()?,
                }
            }
        }
        None
    }

    /// In plain words where the shape is a common one, else the expression itself.
    fn words(&self) -> String {
        let single = |set: u64| (set.count_ones() == 1).then(|| set.trailing_zeros());
        let every_month = self.month == bits(1, 12);
        // By the days it matches, not by how the fields are written: `*/2` restricts. With both day fields
        // restricted as written, a day matching either matches.
        let (all_days, all_weekdays) = (self.day == bits(1, 31), self.weekday == bits(0, 6));
        let both = self.any_day || self.any_weekday;
        let any_day = if both {
            all_days && all_weekdays
        } else {
            all_days || all_weekdays
        };
        let weekdays = both && all_days && !all_weekdays;
        let at = match (single(self.hour), single(self.minute)) {
            (Some(h), Some(m)) => Some(format!("{h:02}:{m:02}")),
            _ => None,
        };
        match at {
            Some(at) if every_month && any_day => format!("every day {at}"),
            Some(at) if every_month && weekdays => {
                format!("every {} {at}", self.weekday_words())
            }
            _ if every_month
                && any_day
                && self.hour == bits(0, 23)
                && single(self.minute).is_some() =>
            {
                format!("every hour at :{:02}", self.minute.trailing_zeros())
            }
            _ => format!("cron \"{}\"", self.source),
        }
    }

    /// Days of the week as runs: `Mon-Fri`, `Sat, Sun`.
    fn weekday_words(&self) -> String {
        const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        // Monday first, so a working week is one run.
        let monday_first: Vec<bool> = (1..=7).map(|n| bit(self.weekday, n % 7)).collect();
        let mut runs = Vec::new();
        let mut i = 0;
        while i < 7 {
            if monday_first.get(i) == Some(&true) {
                let start = i;
                while monday_first.get(i + 1) == Some(&true) {
                    i += 1;
                }
                let name = |n: usize| NAMES.get(n).copied().unwrap_or("?");
                runs.push(match i - start {
                    0 => name(start).to_owned(),
                    1 => format!("{}, {}", name(start), name(i)),
                    _ => format!("{}-{}", name(start), name(i)),
                });
            }
            i += 1;
        }
        runs.join(", ")
    }
}

/// Bits `lo` to `hi` set.
fn bits(lo: u32, hi: u32) -> u64 {
    (lo..=hi).fold(0, |set, n| set | 1 << n)
}

impl fmt::Display for Cron {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn london() -> TimeZone {
        TimeZone::get("Europe/London").unwrap()
    }

    /// Milliseconds of an instant written with its offset.
    fn ms(text: &str) -> u64 {
        u64::try_from(text.parse::<Timestamp>().unwrap().as_millisecond()).unwrap()
    }

    fn cron(text: &str) -> When {
        When::Cron(text.into())
    }

    #[test]
    fn a_cron_repeat_fires_at_its_local_time() {
        let tz = london();
        // Winter: 07:00 London is 07:00 UTC; summer: 06:00 UTC.
        let next = cron("0 7 * * *").next_after(ms("2026-12-04T07:00:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-12-05T07:00:00Z")));
        let next = cron("0 7 * * *").next_after(ms("2026-06-01T08:00:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-06-02T06:00:00Z")));
        let tokyo = TimeZone::get("Asia/Tokyo").unwrap();
        let next = cron("30 9 * * 1-5").next_after(ms("2026-12-04T01:00:00Z"), &tokyo);
        // Friday 4 Dec 10:00 Tokyo is past 09:30, so Monday 7 Dec 09:30 Tokyo.
        assert_eq!(next, Some(ms("2026-12-07T00:30:00Z")));
    }

    #[test]
    fn on_the_day_clocks_go_forward_a_missing_time_fires_at_the_next_minute_that_exists() {
        let tz = london();
        // 29 Mar 2026: 01:00 GMT becomes 02:00 BST; 01:30 does not exist. 02:00 BST is 01:00 UTC.
        let next = cron("30 1 * * *").next_after(ms("2026-03-28T12:00:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-03-29T01:00:00Z")));
        // Then on as usual: 01:30 BST the next day.
        let next = cron("30 1 * * *").next_after(ms("2026-03-29T01:00:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-03-30T00:30:00Z")));
        // Every quarter hour across the gap: 00:45 GMT, then 02:00 BST, once.
        let every = cron("*/15 * * * *");
        let next = every.next_after(ms("2026-03-29T00:45:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-03-29T01:00:00Z")));
        let next = every.next_after(ms("2026-03-29T01:00:00Z"), &tz);
        assert_eq!(next, Some(ms("2026-03-29T01:15:00Z")));
    }

    #[test]
    fn on_the_day_clocks_go_back_a_repeated_time_fires_once() {
        let tz = london();
        // 25 Oct 2026: 02:00 BST becomes 01:00 GMT; 01:30 happens at 00:30 UTC and again at 01:30 UTC.
        let when = cron("30 1 * * *");
        let first = when.next_after(ms("2026-10-24T12:00:00Z"), &tz);
        assert_eq!(first, Some(ms("2026-10-25T00:30:00Z")));
        let second = when.next_after(ms("2026-10-25T00:30:00Z"), &tz);
        assert_eq!(second, Some(ms("2026-10-26T01:30:00Z")));
        // Set during the second pass, it waits for the next day.
        let set_late = when.next_after(ms("2026-10-25T01:10:00Z"), &tz);
        assert_eq!(set_late, Some(ms("2026-10-26T01:30:00Z")));
    }

    #[test]
    fn day_fields_and_odd_expressions() {
        let tz = TimeZone::UTC;
        // Both day fields restricted: either matches (1 Jan 2027 is a Friday; Monday 4 Jan comes after).
        let both = cron("0 0 1 * 1");
        assert_eq!(
            both.next_after(ms("2026-12-31T12:00:00Z"), &tz),
            Some(ms("2027-01-01T00:00:00Z"))
        );
        assert_eq!(
            both.next_after(ms("2027-01-01T00:00:00Z"), &tz),
            Some(ms("2027-01-04T00:00:00Z"))
        );
        // Sunday as 7.
        assert_eq!(
            cron("0 20 * * 7").next_after(ms("2026-12-04T00:00:00Z"), &tz),
            Some(ms("2026-12-06T20:00:00Z"))
        );
        // 29 February, three years away.
        assert_eq!(
            cron("0 0 29 2 *").next_after(ms("2026-12-04T00:00:00Z"), &tz),
            Some(ms("2028-02-29T00:00:00Z"))
        );
        // Never.
        assert_eq!(
            cron("0 0 31 2 *").next_after(ms("2026-12-04T00:00:00Z"), &tz),
            None
        );
    }

    #[test]
    fn bad_cron_expressions_are_refused_plainly() {
        for text in [
            "",
            "* * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "*/0 * * * *",
            "5-1 * * * *",
        ] {
            assert!(text.parse::<Cron>().is_err(), "{text}");
        }
        let error = "0 7 * *".parse::<Cron>().unwrap_err();
        assert!(error.0.contains("five fields"), "{error}");
        assert!("1,2,3-5/2 */4 1-15 1,6 mon"
            .parse::<Cron>()
            .unwrap_err()
            .0
            .contains("day of week"));
    }

    #[test]
    fn an_interval_counts_from_when_it_was_set() {
        let tz = TimeZone::UTC;
        let every = When::Every {
            ms: 60_000,
            from: 1_000_000,
        };
        assert_eq!(every.next_after(1_000_000, &tz), Some(1_060_000));
        assert_eq!(every.next_after(1_059_999, &tz), Some(1_060_000));
        assert_eq!(every.next_after(1_060_000, &tz), Some(1_120_000));
        assert_eq!(every.next_after(0, &tz), Some(1_060_000));
        let once = When::Once(5);
        assert_eq!(once.next_after(4, &tz), Some(5));
        assert_eq!(once.next_after(5, &tz), None);
        assert!(!once.repeats());
        assert!(every.repeats());
    }

    #[test]
    fn a_long_cron_expression_is_refused() {
        let long = format!("0 7 {} * *", vec!["1"; 60].join(","));
        assert!(long.len() > MAX_CRON);
        assert_eq!(
            long.parse::<Cron>(),
            Err(WhenError(
                "a cron expression is at most 100 characters, as in \"0 7 * * 1-5\"".into()
            ))
        );
    }

    #[test]
    fn durations() {
        assert_eq!(parse_span("90s"), Ok(90_000));
        assert_eq!(parse_span("5m"), Ok(300_000));
        assert_eq!(parse_span("1h30m"), Ok(5_400_000));
        assert_eq!(parse_span("2d"), Ok(172_800_000));
        for text in [
            "",
            "5",
            "m",
            "5x",
            "0m",
            "1h 30m",
            "-5m",
            "99999999999999999999d",
        ] {
            assert!(parse_span(text).is_err(), "{text}");
        }
    }

    #[test]
    fn times() {
        let tz = london();
        let now = ms("2026-12-04T10:00:00Z");
        assert_eq!(
            parse_at("2026-12-04 19:00", &tz, now),
            Ok(ms("2026-12-04T19:00:00Z"))
        );
        assert_eq!(
            parse_at("2026-06-04T19:00", &tz, now),
            Ok(ms("2026-06-04T18:00:00Z"))
        );
        assert_eq!(parse_at("19:00", &tz, now), Ok(ms("2026-12-04T19:00:00Z")));
        assert_eq!(
            parse_at("2026-12-04T19:00:00+01:00", &tz, now),
            Ok(ms("2026-12-04T18:00:00Z"))
        );
        // A missing local time is the next minute that exists; a repeated one the first.
        assert_eq!(
            parse_at("2026-03-29 01:30", &tz, now),
            Ok(ms("2026-03-29T01:00:00Z"))
        );
        assert_eq!(
            parse_at("2026-10-25 01:30", &tz, now),
            Ok(ms("2026-10-25T00:30:00Z"))
        );
        for text in ["tomorrow", "7pm", "2026-13-01 10:00", ""] {
            assert!(parse_at(text, &tz, now).is_err(), "{text}");
        }
    }

    #[test]
    fn plain_words() {
        let tz = london();
        let now = ms("2026-12-04T10:00:00Z");
        assert_eq!(cron("0 7 * * *").words(&tz, now), "every day 07:00");
        assert_eq!(cron("30 8 * * 1-5").words(&tz, now), "every Mon-Fri 08:30");
        assert_eq!(cron("0 20 * * 0").words(&tz, now), "every Sun 20:00");
        assert_eq!(cron("0 9 * * 6,0").words(&tz, now), "every Sat, Sun 09:00");
        assert_eq!(
            cron("0 9 * * 1,3,5").words(&tz, now),
            "every Mon, Wed, Fri 09:00"
        );
        assert_eq!(cron("15 * * * *").words(&tz, now), "every hour at :15");
        // A restricted day field is never hidden: by the days it fires on.
        assert_eq!(cron("0 7 */2 * *").words(&tz, now), "cron \"0 7 */2 * *\"");
        assert_eq!(cron("0 * */2 * *").words(&tz, now), "cron \"0 * */2 * *\"");
        assert_eq!(
            cron("0 7 * * */2").words(&tz, now),
            "every Tue, Thu, Sat, Sun 07:00"
        );
        assert_eq!(cron("0 7 1-31 * 1-5").words(&tz, now), "every day 07:00");
        assert_eq!(cron("0 7 1 * 1-5").words(&tz, now), "cron \"0 7 1 * 1-5\"");
        assert_eq!(
            cron("*/15 9-17 * * 1-5").words(&tz, now),
            "cron \"*/15 9-17 * * 1-5\""
        );
        assert_eq!(
            When::Once(ms("2026-12-04T19:00:00Z")).words(&tz, now),
            "once 4 Dec 19:00"
        );
        assert_eq!(
            When::Once(ms("2027-01-04T19:00:00Z")).words(&tz, now),
            "once 4 Jan 2027 19:00"
        );
        let every = |ms| When::Every { ms, from: 0 }.words(&tz, now);
        assert_eq!(every(7_200_000), "every 2 hours");
        assert_eq!(every(5_400_000), "every 1 hour 30 minutes");
        assert_eq!(every(60_000), "every 1 minute");
        assert_eq!(span_words(1_500), "1 second");
    }

    #[test]
    fn stored_shape() {
        let json = |w: &When| serde_json::to_value(w).unwrap();
        assert_eq!(json(&When::Once(5)), serde_json::json!({"once": 5}));
        assert_eq!(
            json(&When::Every {
                ms: 60_000,
                from: 1
            }),
            serde_json::json!({"every": {"ms": 60_000, "from": 1}})
        );
        assert_eq!(
            json(&cron("0 7 * * *")),
            serde_json::json!({"cron": "0 7 * * *"})
        );
    }
}
