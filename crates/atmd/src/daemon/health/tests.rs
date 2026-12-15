use super::*;
use crate::{
    daemon::{auth::Fence, people, schedule::Scheduler, watch},
    incident::{Incident, Kind},
};
use atm_core::{address::Address, id::ValidId, message::Draft};
use atm_protocol::{code, PersonTzParams};
use std::{fs, path::Path, time::Duration};

fn daemon(path: &Path) -> Daemon {
    let interval = Duration::from_secs(60);
    let schedules =
        Scheduler::open(path.join("schedules.json"), interval, interval, interval).unwrap();
    Daemon::for_test(path, schedules)
}

fn owner_name() -> ValidId {
    crate::procid::own_login().unwrap().parse().unwrap()
}

fn owner() -> Caller {
    Caller::Person(owner_name())
}

fn ms(text: &str) -> u64 {
    let at: Timestamp = text.parse().unwrap();
    at.as_millisecond().try_into().unwrap()
}

#[test]
fn the_last_seven_dates_are_local_dates_even_across_a_clock_change() {
    let zone = TimeZone::get("America/Los_Angeles").unwrap();
    let report = by_day(
        zone,
        ms("2026-03-10T02:00:00Z"), // Still March 9 for the owner.
        vec![
            ms("2026-03-03T07:59:59Z"),
            ms("2026-03-08T07:59:59Z"),
            ms("2026-03-08T08:00:00Z"),
        ],
        vec![ms("2026-03-09T06:59:59Z")],
        vec![ms("2026-03-09T07:00:00Z"), ms("2026-03-10T02:00:01Z")],
    )
    .unwrap();
    assert_eq!(report.zone, "America/Los_Angeles");
    let days = report
        .days
        .iter()
        .map(|d| {
            (
                d.date.as_str(),
                d.double_answers,
                d.held_deliveries,
                d.unnoticed_stops,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        days,
        [
            ("2026-03-03", 0, 0, 0),
            ("2026-03-04", 0, 0, 0),
            ("2026-03-05", 0, 0, 0),
            ("2026-03-06", 0, 0, 0),
            ("2026-03-07", 1, 0, 0),
            ("2026-03-08", 1, 1, 0),
            ("2026-03-09", 0, 0, 1),
        ]
    );
}

#[test]
fn health_counts_a_held_spell_once_from_durable_history_without_its_details() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let d = daemon(root);
    let caller = owner();
    assert_eq!(report(&d, &caller).unwrap().zone, "UTC");
    people::tz(
        &d,
        &caller,
        PersonTzParams {
            name: owner_name(),
            tz: Some("Asia/Kolkata".into()),
        },
    )
    .unwrap();
    let incident = Incident {
        at: now_ms(),
        seat: "quiet-seat".parse().unwrap(),
        kind: Kind::HeldDelivery,
    };
    let draft = Draft {
        from: Address::Agent("quiet-seat".into()),
        to: Address::Agent("chief".into()),
        reply_to: None,
        sent_at: None,
        firing: None,
        body: "not for a manager's report".into(),
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
    };
    assert!(d
        .store()
        .append_incident_notice(draft.clone(), incident.clone())
        .unwrap()
        .is_some());
    assert!(d
        .store()
        .append_incident_notice(draft, incident)
        .unwrap()
        .is_none());
    drop(d);
    let summary = report(&daemon(root), &caller).unwrap();
    assert_eq!(summary.zone, "Asia/Kolkata");
    assert_eq!(
        summary
            .days
            .iter()
            .map(|d| d.held_deliveries)
            .sum::<usize>(),
        1
    );
    let json = serde_json::to_string(&summary).unwrap();
    for private in [
        "quiet-seat",
        "chief",
        "not for a manager",
        "reply_to",
        "incident\"",
    ] {
        assert!(!json.contains(private));
    }
}

#[test]
fn only_owner_and_unfenced_manage_seats_get_past_authorization() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let mut record = watch::tests::test_record();
    let ordinary = Caller::Agent(Box::new(record.clone()), None);
    record.manage = true;
    let ungranted = Caller::Agent(Box::new(record.clone()), None);
    record.grants.manage = true;
    let manager = Caller::Agent(Box::new(record.clone()), None);
    let fenced = Caller::Agent(Box::new(record.clone()), Some(Fence::NoLiveRun));
    record.seat = None;
    let throwaway = Caller::Agent(Box::new(record), None);
    let non_owner = Caller::Person("not-the-owner".parse().unwrap());
    for caller in [&owner(), &manager] {
        assert_eq!(report(&d, caller).unwrap().days.len(), 7);
    }

    // Refusal must happen without reading even a corrupt incident file.
    fs::write(tmp.path().join("unnoticed-stops.json"), "corrupt").unwrap();
    for caller in [ordinary, ungranted, fenced, throwaway, non_owner] {
        assert_eq!(report(&d, &caller).unwrap_err().code, code::REFUSED);
    }
    assert_ne!(report(&d, &manager).unwrap_err().code, code::REFUSED);
}
