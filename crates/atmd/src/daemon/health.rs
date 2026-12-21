//! Owner/manager-only counts of messaging incidents known to this daemon.

#[cfg(test)]
mod tests;

use super::{agent::now_ms, internal, refused, Caller, Daemon};
use atm_core::id::SeatName;
use atm_protocol::{HealthDay, HealthReport, WireError};
use jiff::{civil::Date, tz::TimeZone, Timestamp};
use std::collections::BTreeMap;

pub(super) fn report(d: &Daemon, caller: &Caller) -> Result<HealthReport, WireError> {
    match caller {
        Caller::Person(name) if d.people().is_owner(name) => (),
        Caller::Agent(record, None) if record.seat.is_some() && caller.can_manage() => (),
        _ => {
            return Err(refused(
                "only the owner or a manage seat can read messaging health",
            ))
        }
    }
    let zone = d.people().owner_time_zone().unwrap_or(TimeZone::UTC);
    let now = now_ms();
    let stops = d.unnoticed_stops.times().map_err(|error| {
        eprintln!("atmd: cannot read unnoticed stops: {error}");
        internal("cannot read messaging health")
    })?;
    let doubles = d.store().second_answer_times();
    let held = d.store().held_delivery_times();
    by_day(zone, now, doubles, held, stops)
}

fn date(at: u64, zone: &TimeZone) -> Option<Date> {
    let timestamp = Timestamp::from_millisecond(i64::try_from(at).ok()?).ok()?;
    Some(timestamp.to_zoned(zone.clone()).date())
}

fn by_day(
    zone: TimeZone,
    now: u64,
    doubles: Vec<u64>,
    held: Vec<u64>,
    stops: Vec<u64>,
) -> Result<HealthReport, WireError> {
    let mut day = date(now, &zone).ok_or_else(|| internal("cannot date messaging health"))?;
    let mut days = BTreeMap::new();
    for _ in 0..7 {
        days.insert(
            day,
            HealthDay {
                date: day.to_string(),
                double_answers: 0,
                held_deliveries: 0,
                unnoticed_stops: 0,
            },
        );
        day = day.yesterday().map_err(internal)?;
    }
    let mut count = |at, increment: fn(&mut HealthDay)| {
        if at <= now {
            if let Some(day) = date(at, &zone).and_then(|date| days.get_mut(&date)) {
                increment(day);
            }
        }
    };
    for at in doubles {
        count(at, |day| day.double_answers += 1);
    }
    for at in held {
        count(at, |day| day.held_deliveries += 1);
    }
    for at in stops {
        count(at, |day| day.unnoticed_stops += 1);
    }
    Ok(HealthReport {
        zone: zone.iana_name().unwrap_or("UTC").to_owned(),
        days: days.into_values().collect(),
    })
}

pub(super) fn record_stop(d: &Daemon, seat: Option<&SeatName>, at: u64) {
    if let Some(seat) = seat {
        if let Err(error) = d.unnoticed_stops.record(seat.clone(), at) {
            eprintln!("atmd: cannot record unnoticed stop for {seat}: {error}");
        }
    }
}
