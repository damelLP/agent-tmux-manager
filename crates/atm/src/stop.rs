//! The CLI and chat's shared details for stopping an agent.

use atm_protocol::StopSchedules;
use std::time::Duration;

/// How long to wait for atmd to finish a stop.
pub const WAIT: Duration = Duration::from_secs(40);

/// The notice for a stopped seat with live schedules.
pub fn schedules_line(seat: &str, s: &StopSchedules, now: u64) -> String {
    let plural = if s.count == 1 { "" } else { "s" };
    let zone = jiff::tz::TimeZone::get(&s.tz).unwrap_or(jiff::tz::TimeZone::UTC);
    format!(
        "{seat} has {} live schedule{plural}; the next is due {} ({}) and atmd will start {seat} for it \
         (atm schedule pause {seat} prevents that)",
        s.count,
        atm_core::schedule::moment(s.next, &zone, now),
        s.tz
    )
}
