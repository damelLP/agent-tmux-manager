//! The schedules atmd holds (scheduling design), kept in `<state>/schedules.json` and rewritten whole. What happens
//! to them as time passes and as firings end is here, and is pure: the daemon's scheduler stores, starts and hands
//! on what it says, and saves the diary before it acts on it.

use atm_core::address::Address;
use atm_core::id::ScheduleId;
use atm_core::limits::TRIES;
use atm_core::message::CheckResult;
use atm_core::schedule::When;
use atm_protocol::{Occurrence, ScheduleView, Status};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::Path;

/// One schedule, as stored.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Schedule {
    /// `s3`: never used again once removed.
    pub id: ScheduleId,
    /// The seat it wakes or sends from.
    pub seat: String,
    /// Who its messages go to.
    #[serde(rename = "for")]
    pub for_: Address,
    /// Who set it, stamped by the daemon.
    pub set_by: Address,
    pub set_at: u64,
    pub when: When,
    /// The zone `when` is read and shown in.
    pub tz: String,
    pub text: String,
    #[serde(default)]
    pub say: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default)]
    pub paused: bool,
    /// The next occasion not yet fired; `None` once a one-off has fired.
    pub next: Option<u64>,
    /// The latest occasion that came due, open or closed.
    #[serde(default)]
    pub occurrence: Option<Occurrence>,
    /// The current open occurrence's result, kept once for all its tries (not in the list view).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_result: Option<CheckResult>,
    /// Private detail for the latest occurrence if its last try could not start the seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_failure: Option<String>,
}

impl Schedule {
    /// Its occurrence, while not yet ended.
    pub fn open(&self) -> Option<&Occurrence> {
        self.occurrence.as_ref().filter(|o| o.status.open())
    }

    pub fn open_mut(&mut self) -> Option<&mut Occurrence> {
        self.occurrence.as_mut().filter(|o| o.status.open())
    }

    /// It has a firing still to come and is not paused.
    pub fn live(&self) -> bool {
        !self.paused && (self.next.is_some() || self.open().is_some())
    }

    /// Its open occurrence ends, in the status `how` makes of how late the turn running then had begun.
    pub fn close(&mut self, how: impl FnOnce(u64) -> Status) {
        if let Some(o) = self.open_mut() {
            let late_ms = match o.status {
                Status::InHand { taken, .. } => taken.saturating_sub(o.due),
                Status::ToRetry { late_ms, .. } => late_ms,
                _ => 0,
            };
            o.status = how(late_ms);
            self.check_result = None;
            self.start_failure = None;
        }
    }

    /// A check completed for this occasion. A paused, stopped or replaced one no longer wants it.
    pub fn finish_check(&mut self, due: u64, result: CheckResult) -> bool {
        if self.paused {
            return false;
        }
        let Some(o) = self
            .open_mut()
            .filter(|o| o.due == due && o.status == Status::Checking)
        else {
            return false;
        };
        if result.quiet() {
            o.status = Status::Quiet;
        } else {
            o.status = Status::Due { number: 1 };
            self.check_result = Some(result);
        }
        true
    }

    /// The try waiting or in hand failed: it is tried again `gap` from `now`, or after the last try the
    /// occurrence ends failed. True if it ended.
    pub fn failed_try(&mut self, why: &str, now: u64, gap: u64) -> bool {
        let Some(o) = self.open_mut() else {
            return false;
        };
        let (attempt, late_ms) = match &o.status {
            Status::Waiting { attempt } => (attempt.clone(), 0),
            Status::InHand { attempt, taken } => (attempt.clone(), taken.saturating_sub(o.due)),
            _ => return false,
        };
        if attempt.number < TRIES {
            o.status = Status::ToRetry {
                attempt,
                at: now.saturating_add(gap),
                late_ms,
            };
            return false;
        }
        let why = why.to_owned();
        self.close(|late_ms| Status::Failed { why, late_ms });
        true
    }

    /// A one-off that fired and did not fail: it leaves the list.
    pub fn done(&self) -> bool {
        !self.when.repeats()
            && self.next.is_none()
            && self
                .occurrence
                .as_ref()
                .is_some_and(|o| matches!(o.status, Status::Done { .. } | Status::Quiet))
    }

    /// Ends a pause. A repeat skips the occasions that passed meanwhile and carries on from its next one. A
    /// one-off whose time passed fires late, at the next look: `true`.
    pub fn resume(&mut self, now: u64, tz: &TimeZone) -> bool {
        if !self.paused {
            return false;
        }
        self.paused = false;
        match self.next {
            Some(next) if next <= now && self.when.repeats() => {
                self.next = self.when.next_after(now, tz);
                false
            }
            Some(next) => next <= now,
            None => false,
        }
    }

    pub fn view(&self, tz: &TimeZone, now: u64, for_person: bool) -> ScheduleView {
        let mut occurrence = self.occurrence.clone();
        if for_person {
            if let (Some(detail), Some(o)) = (&self.start_failure, &mut occurrence) {
                if let Status::Failed { why, .. } = &mut o.status {
                    why.clone_from(detail);
                }
            }
        }
        ScheduleView {
            id: self.id.to_string(),
            seat: self.seat.clone(),
            for_: self.for_.clone(),
            set_by: self.set_by.clone(),
            when: self.when.clone(),
            tz: self.tz.clone(),
            text: self.text.clone(),
            check: self.check.clone(),
            say: self.say,
            paused: self.paused,
            next: self.next,
            occurrence,
            words: self.when.words(tz, now),
        }
    }
}

/// A schedule message that is owed: kept in the diary with the change that owes it, and dropped once the
/// message log has it. An occasional duplicate after a crash between these writes is preferable to losing the
/// message, both for firing notices and for `--say`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Owed {
    /// The seat it is from.
    pub from: Address,
    pub to: Address,
    /// The firing it answers, if it was stored.
    #[serde(default)]
    pub reply_to: Option<atm_core::id::MessageId>,
    pub body: String,
    /// A scheduled text, not a notice about a firing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub say: bool,
    /// A skip is a new notice to the setter, not an answer admitted with the firing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_notice: bool,
}

/// Every schedule, the number of the last id given, and the messages owed.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Diary {
    next_id: u64,
    pub schedules: Vec<Schedule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed: Vec<Owed>,
}

impl Diary {
    /// The diary at `path`, or an empty one if there is none yet. A diary that cannot be read is an error, never
    /// an empty diary: that would drop every reminder without a word. One saved before occurrences is read too.
    pub fn load(path: &Path) -> io::Result<Diary> {
        match fs::read(path) {
            Ok(bytes) => {
                let mut diary: Value = serde_json::from_slice(&bytes)?;
                upgrade(&mut diary);
                let mut diary: Self = serde_json::from_value(diary)?;
                for owed in &mut diary.owed {
                    // In the previous format only the daemon's `Skipped sN: ...` notice identified this case.
                    // Other notices can also lack a reply anchor, and scheduled text can use any wording.
                    if !owed.say
                        && owed.reply_to.is_none()
                        && owed
                            .body
                            .strip_prefix("Skipped ")
                            .and_then(|rest| rest.split_once(": "))
                            .is_some_and(|(id, _)| id.parse::<ScheduleId>().is_ok())
                    {
                        owed.skip_notice = true;
                    }
                }
                Ok(diary)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Diary::default()),
            Err(error) => Err(error),
        }
    }

    /// Writes the diary whole: a new file, synced, renamed over the old one, and the folder synced.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::fs_atomic::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Adds `schedule` under a new id, which it returns.
    pub fn add(&mut self, make: impl FnOnce(ScheduleId) -> Schedule) -> io::Result<ScheduleId> {
        let id = self
            .next_id
            .checked_add(1)
            .and_then(ScheduleId::new)
            .ok_or_else(|| io::Error::other("schedule ids exhausted"))?;
        self.next_id = id.number();
        self.schedules.push(make(id));
        Ok(id)
    }

    pub fn get(&self, id: ScheduleId) -> Option<&Schedule> {
        self.schedules.iter().find(|s| s.id == id)
    }

    pub fn get_mut(&mut self, id: ScheduleId) -> Option<&mut Schedule> {
        self.schedules.iter_mut().find(|s| s.id == id)
    }

    pub fn remove(&mut self, id: ScheduleId) -> Option<Schedule> {
        let place = self.schedules.iter().position(|s| s.id == id)?;
        Some(self.schedules.remove(place))
    }

    /// The schedule whose open occurrence's try is message `id`.
    pub fn by_message_mut(&mut self, id: &atm_core::id::MessageId) -> Option<&mut Schedule> {
        self.schedules.iter_mut().find(|s| {
            s.open()
                .and_then(|o| o.status.attempt())
                .is_some_and(|t| &t.message == id)
        })
    }

    /// One-offs that fired and did not fail leave the list.
    pub fn sweep(&mut self) {
        self.schedules.retain(|s| !s.done());
    }

    /// Moves the diary on to `now`: an occasion that has come opens an occurrence, and a try whose time
    /// has come begins. True if anything changed.
    ///
    /// Occasions that passed unfired (an outage, a suspended machine) fire once, for the first of them, and the
    /// next occasion is worked out from now. While an occurrence is open, its schedule's occasions are skipped
    /// (one at a time). `next` is always after the last occasion fired, so a clock set backwards never fires one
    /// a second time.
    pub fn advance(&mut self, now: u64, zone: &dyn Fn(&str) -> TimeZone) -> bool {
        let mut changed = false;
        for s in &mut self.schedules {
            // Paused: no new work, not even the next try; resumed, the try is due at once.
            if s.paused {
                continue;
            }
            if let Some(o) = &mut s.occurrence {
                if let Status::ToRetry { attempt, at, .. } = &o.status {
                    if *at <= now {
                        let number = attempt.number.saturating_add(1);
                        o.status = Status::Due { number };
                        changed = true;
                    }
                }
            }
            let Some(due) = s.next.filter(|next| *next <= now) else {
                continue;
            };
            s.next = s.when.next_after(now, &zone(&s.tz));
            if s.open().is_none() {
                s.check_result = None;
                s.start_failure = None;
                let status = if s.check.is_some() {
                    Status::Checking
                } else {
                    Status::Due { number: 1 }
                };
                s.occurrence = Some(Occurrence {
                    due,
                    told: false,
                    status,
                    cost: None,
                });
            }
            changed = true;
        }
        if changed {
            self.sweep();
        }
        changed
    }
}

/// Rewrites, in place, a diary saved before occurrences (up to `d1ed432`): each schedule's `firing` (open) or else
/// its `last` (closed) becomes its `occurrence`. Fields it no longer has (`skipped`, `shown`, `unread`, an owed
/// notice's `after`) are left for serde to ignore.
fn upgrade(diary: &mut Value) {
    let Some(schedules) = diary.get_mut("schedules").and_then(Value::as_array_mut) else {
        return;
    };
    for s in schedules.iter_mut().filter_map(Value::as_object_mut) {
        let firing = s.remove("firing").filter(|f| !f.is_null());
        let last = s.remove("last").filter(|l| !l.is_null());
        if s.get("occurrence").is_some_and(|o| !o.is_null()) {
            continue;
        }
        let occurrence = match (firing, last) {
            (Some(firing), _) => opened(&firing),
            (None, Some(last)) => closed(&last),
            (None, None) => None,
        };
        if let Some(occurrence) = occurrence {
            s.insert("occurrence".into(), occurrence);
        }
    }
}

/// An old `firing`: between tries, in hand (taken), waiting (stored) or due (not yet stored).
fn opened(firing: &Value) -> Option<Value> {
    let due = firing.get("due")?.as_u64()?;
    let number = firing.get("try").and_then(Value::as_u64).unwrap_or(1);
    let field = |name: &str| firing.get(name).and_then(Value::as_u64);
    let message = firing.get("message").and_then(Value::as_str);
    let attempt = |message: &str| json!({"number": number, "message": message});
    let status = match (message, field("retry_at"), field("taken")) {
        (Some(m), Some(at), taken) => {
            let late_ms = taken.map_or(0, |taken| taken.saturating_sub(due));
            json!({"kind": "to_retry", "try": attempt(m), "at": at, "late_ms": late_ms})
        }
        // Between tries with no message: what it becomes once the next try begins.
        (None, Some(_), _) => json!({"kind": "due", "number": number.saturating_add(1)}),
        (Some(m), None, Some(taken)) => {
            json!({"kind": "in_hand", "try": attempt(m), "taken": taken})
        }
        (Some(m), None, None) => json!({"kind": "waiting", "try": attempt(m)}),
        (None, None, _) => json!({"kind": "due", "number": number}),
    };
    let told = firing.get("told").and_then(Value::as_bool).unwrap_or(false);
    Some(json!({"due": due, "told": told, "status": status}))
}

/// An old `last`: how its firing ended.
fn closed(last: &Value) -> Option<Value> {
    let due = last.get("due")?.as_u64()?;
    let late_ms = last.get("late_ms").and_then(Value::as_u64).unwrap_or(0);
    let outcome = last.get("outcome")?;
    let status = match outcome.get("kind")?.as_str()? {
        "ok" => json!({"kind": "done", "late_ms": late_ms}),
        "failed" => {
            let why = outcome.get("why").and_then(Value::as_str).unwrap_or("");
            json!({"kind": "failed", "why": why, "late_ms": late_ms})
        }
        kind @ ("stopped" | "interrupted") => json!({"kind": kind, "late_ms": late_ms}),
        _ => return None,
    };
    Some(json!({"due": due, "told": false, "status": status}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_protocol::Try;

    const MIN: u64 = 60_000;

    fn utc(_: &str) -> TimeZone {
        TimeZone::UTC
    }

    fn schedule(when: When, next: Option<u64>) -> Schedule {
        Schedule {
            id: "s1".parse().unwrap(),
            seat: "assistant".into(),
            for_: Address::Person("ada".into()),
            set_by: Address::Person("ada".into()),
            set_at: 0,
            when,
            tz: "UTC".into(),
            text: "Remind Ada to take out the rubbish".into(),
            say: false,
            check: None,
            paused: false,
            next,
            occurrence: None,
            check_result: None,
            start_failure: None,
        }
    }

    fn diary(schedules: Vec<Schedule>) -> Diary {
        let mut diary = Diary::default();
        for s in schedules {
            diary.add(|id| Schedule { id, ..s }).unwrap();
        }
        diary
    }

    fn occurrence(diary: &Diary, id: &str) -> Occurrence {
        diary
            .get(id.parse().unwrap())
            .and_then(|s| s.occurrence.clone())
            .unwrap()
    }

    fn attempt(number: u32, message: &str) -> Try {
        Try {
            number,
            message: message.parse().unwrap(),
        }
    }

    #[test]
    fn a_one_off_fires_once_at_its_time_and_leaves_the_list_when_it_went_well() {
        let mut b = diary(vec![schedule(When::Once(10 * MIN), Some(10 * MIN))]);
        assert!(!b.advance(10 * MIN - 1, &utc));
        assert!(b.advance(10 * MIN, &utc));
        let o = occurrence(&b, "s1");
        assert_eq!((o.due, o.status), (10 * MIN, Status::Due { number: 1 }));
        assert_eq!(b.get("s1".parse().unwrap()).unwrap().next, None);
        assert!(!b.advance(20 * MIN, &utc), "nothing more to fire");
        let s = b.get_mut("s1".parse().unwrap()).unwrap();
        s.open_mut().unwrap().status = Status::InHand {
            attempt: attempt(1, "m1"),
            taken: 10 * MIN + 2_000,
        };
        s.close(|late_ms| Status::Done { late_ms });
        assert_eq!(
            s.occurrence.as_ref().unwrap().status,
            Status::Done { late_ms: 2_000 }
        );
        b.sweep();
        assert!(b.get("s1".parse().unwrap()).is_none());
    }

    #[test]
    fn checking_skips_later_occasions_and_a_quiet_one_off_leaves_the_diary() {
        let repeat = When::Every { ms: MIN, from: 0 };
        let checked = |when| Schedule {
            check: Some("true".into()),
            ..schedule(when, Some(MIN))
        };
        let mut b = diary(vec![checked(repeat), checked(When::Once(MIN))]);
        assert!(b.advance(MIN, &utc));
        assert_eq!(occurrence(&b, "s1").status, Status::Checking);
        assert!(b.advance(2 * MIN, &utc));
        assert_eq!(occurrence(&b, "s1").due, MIN);
        let one = "s2".parse().unwrap();
        assert!(b.get_mut(one).unwrap().finish_check(
            MIN,
            CheckResult {
                exit: atm_core::message::CheckExit::Exited { code: 0 },
                stdout: String::new(),
                stderr: String::new(),
                cut: false,
            }
        ));
        b.sweep();
        assert!(b.get(one).is_none());
        assert!(b.owed.is_empty());
    }

    #[test]
    fn a_say_occasion_stays_due_until_the_scheduler_checks_its_recipient() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("schedules.json");
        let mut b = diary(vec![Schedule {
            say: true,
            ..schedule(When::Every { ms: MIN, from: 0 }, Some(MIN))
        }]);
        assert!(!b.advance(MIN - 1, &utc));
        assert!(b.advance(MIN, &utc));
        b.save(&path).unwrap();
        let mut b = Diary::load(&path).unwrap();
        assert!(!b.advance(MIN, &utc));
        assert_eq!(occurrence(&b, "s1").status, Status::Due { number: 1 });
        assert!(b.owed.is_empty());
    }

    #[test]
    fn stopped_between_tries_it_ends_as_late_as_the_failed_try_was_taken() {
        let mut b = diary(vec![schedule(When::Once(MIN), Some(MIN))]);
        b.advance(MIN, &utc);
        let s = b.get_mut("s1".parse().unwrap()).unwrap();
        s.open_mut().unwrap().status = Status::InHand {
            attempt: attempt(1, "m1"),
            taken: MIN + 90_000,
        };
        assert!(!s.failed_try("no text", MIN + 100_000, 5_000));
        s.close(|late_ms| Status::Stopped { late_ms });
        assert_eq!(
            occurrence(&b, "s1").status,
            Status::Stopped { late_ms: 90_000 }
        );
    }

    #[test]
    fn after_an_outage_each_schedule_fires_once_for_its_first_missed_occasion() {
        let every = When::Every { ms: MIN, from: 0 };
        let mut b = diary(vec![
            schedule(every, Some(MIN)),
            schedule(When::Once(MIN + 500), Some(MIN + 500)),
        ]);
        // Down across three occasions of the repeat (1, 2, 3 min) and the one-off.
        assert!(b.advance(3 * MIN + 30_000, &utc));
        assert_eq!(occurrence(&b, "s1").due, MIN);
        assert_eq!(
            b.get("s1".parse().unwrap()).unwrap().next,
            Some(4 * MIN),
            "in the future"
        );
        assert_eq!(occurrence(&b, "s2").due, MIN + 500);
        // A clock set backwards fires nothing again.
        assert!(!b.advance(2 * MIN, &utc));
    }

    #[test]
    fn one_occurrence_at_a_time_and_a_closed_one_gives_way_to_the_next() {
        let mut b = diary(vec![schedule(When::Every { ms: MIN, from: 0 }, Some(MIN))]);
        b.advance(MIN, &utc);
        b.advance(2 * MIN, &utc);
        b.advance(4 * MIN, &utc);
        assert_eq!(occurrence(&b, "s1").due, MIN, "the open one is kept");
        assert_eq!(b.get("s1".parse().unwrap()).unwrap().next, Some(5 * MIN));
        b.get_mut("s1".parse().unwrap())
            .unwrap()
            .close(|late_ms| Status::Done { late_ms });
        b.advance(5 * MIN, &utc);
        let o = occurrence(&b, "s1");
        assert_eq!((o.due, o.status), (5 * MIN, Status::Due { number: 1 }));
    }

    #[test]
    fn a_failed_try_is_tried_again_up_to_three_times_then_ends_failed() {
        let mut b = diary(vec![schedule(When::Every { ms: MIN, from: 0 }, Some(MIN))]);
        b.advance(MIN, &utc);
        for number in 1..TRIES {
            let s = b.get_mut("s1".parse().unwrap()).unwrap();
            // Due: no try with its seat, so nothing to fail.
            assert!(!s.failed_try("no text", MIN, 5));
            let given = attempt(number, &format!("m{number}"));
            s.open_mut().unwrap().status = Status::Waiting {
                attempt: given.clone(),
            };
            assert!(!s.failed_try("no text", MIN, 5));
            let retry = Status::ToRetry {
                attempt: given,
                at: MIN + 5,
                late_ms: 0,
            };
            assert_eq!(occurrence(&b, "s1").status, retry);
            assert!(!b.advance(MIN + 4, &utc));
            assert!(b.advance(MIN + 5, &utc));
            let next = Status::Due { number: number + 1 };
            assert_eq!(occurrence(&b, "s1").status, next);
        }
        let s = b.get_mut("s1".parse().unwrap()).unwrap();
        s.open_mut().unwrap().status = Status::InHand {
            attempt: attempt(TRIES, "m3"),
            taken: MIN + 1_000,
        };
        assert!(s.failed_try("no text", MIN, 5));
        let failed = Status::Failed {
            why: "no text".into(),
            late_ms: 1_000,
        };
        assert_eq!(s.occurrence.as_ref().unwrap().status, failed);
        assert!(s.open().is_none() && s.live(), "the repeat stays live");
    }

    #[test]
    fn a_failed_one_off_stays_in_the_list() {
        let mut b = diary(vec![schedule(When::Once(MIN), Some(MIN))]);
        b.advance(MIN, &utc);
        b.get_mut("s1".parse().unwrap())
            .unwrap()
            .close(|late_ms| Status::Stopped { late_ms });
        b.sweep();
        assert!(b.get("s1".parse().unwrap()).is_some());
        assert!(!b.get("s1".parse().unwrap()).unwrap().live());
    }

    #[test]
    fn a_paused_schedule_does_not_fire_and_resume_skips_or_fires() {
        let mut b = diary(vec![
            schedule(When::Every { ms: MIN, from: 0 }, Some(MIN)),
            schedule(When::Once(MIN), Some(MIN)),
        ]);
        for s in &mut b.schedules {
            s.paused = true;
        }
        assert!(!b.advance(3 * MIN + 1, &utc));
        assert!(b.schedules.iter().all(|s| s.occurrence.is_none()));
        let repeat = b.get_mut("s1".parse().unwrap()).unwrap();
        assert!(!repeat.resume(3 * MIN + 1, &TimeZone::UTC));
        assert_eq!(repeat.next, Some(4 * MIN));
        let once = b.get_mut("s2".parse().unwrap()).unwrap();
        assert!(once.resume(3 * MIN + 1, &TimeZone::UTC));
        assert!(b.advance(3 * MIN + 1, &utc));
        assert_eq!(occurrence(&b, "s2").due, MIN, "fires late");
        assert!(b.get("s1".parse().unwrap()).unwrap().occurrence.is_none());
        assert!(b.advance(4 * MIN, &utc));
        assert_eq!(occurrence(&b, "s1").due, 4 * MIN);
    }

    #[test]
    fn the_diary_survives_a_save_and_ids_are_never_reused() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("schedules.json");
        assert_eq!(Diary::load(&path).unwrap(), Diary::default());
        let mut b = diary(vec![schedule(When::Once(MIN), Some(MIN))]);
        b.advance(MIN, &utc);
        b.save(&path).unwrap();
        let mut back = Diary::load(&path).unwrap();
        assert_eq!(back, b);
        back.remove("s1".parse().unwrap());
        let added = back
            .add(|id| Schedule {
                id,
                ..schedule(When::Once(MIN), Some(MIN))
            })
            .unwrap();
        assert_eq!(added.to_string(), "s2");
        fs::write(&path, b"{").unwrap();
        assert!(Diary::load(&path).is_err());
    }

    #[test]
    fn a_diary_saved_before_occurrences_is_read_in_every_state() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("schedules.json");
        // As d1ed432 wrote it, with the fields since cut.
        let old = |firing: Value, last: Value| {
            json!({
                "id": "s1", "seat": "assistant", "for": "@ada", "set_by": "@ada", "set_at": 0,
                "when": {"every": {"ms": 60_000, "from": 0}}, "tz": "UTC", "text": "x", "paused": false,
                "next": 120_000, "skipped": 4, "last": last, "firing": firing,
            })
        };
        let last = json!({"due": 1, "outcome": {"kind": "ok"}, "late_ms": 0, "skipped": 0});
        let firing = |extra: Value| {
            let mut f = json!({"due": 60_000, "try": 2, "skipped": 1, "told": true, "shown": true, "unread": ["m1"]});
            if let (Some(f), Some(extra)) = (f.as_object_mut(), extra.as_object()) {
                f.extend(extra.clone());
            }
            f
        };
        let told = |status| {
            Some(Occurrence {
                due: 60_000,
                told: true,
                status,
                cost: None,
            })
        };
        let cases = [
            (
                firing(json!({})),
                Value::Null,
                told(Status::Due { number: 2 }),
            ),
            (
                firing(json!({"message": "m5"})),
                last.clone(),
                told(Status::Waiting {
                    attempt: attempt(2, "m5"),
                }),
            ),
            (
                firing(json!({"message": "m5", "taken": 61_000})),
                Value::Null,
                told(Status::InHand {
                    attempt: attempt(2, "m5"),
                    taken: 61_000,
                }),
            ),
            (
                firing(json!({"message": "m5", "taken": 61_000, "retry_at": 300_000})),
                Value::Null,
                told(Status::ToRetry {
                    attempt: attempt(2, "m5"),
                    at: 300_000,
                    late_ms: 1_000,
                }),
            ),
            (
                firing(json!({"retry_at": 300_000})),
                Value::Null,
                told(Status::Due { number: 3 }),
            ),
            (
                Value::Null,
                json!({"due": 1, "outcome": {"kind": "failed", "why": "boom"}, "late_ms": 90_000, "skipped": 2}),
                Some(Occurrence {
                    due: 1,
                    told: false,
                    status: Status::Failed {
                        why: "boom".into(),
                        late_ms: 90_000,
                    },
                    cost: None,
                }),
            ),
            (
                Value::Null,
                json!({"due": 1, "outcome": {"kind": "stopped"}}),
                Some(Occurrence {
                    due: 1,
                    told: false,
                    status: Status::Stopped { late_ms: 0 },
                    cost: None,
                }),
            ),
            (Value::Null, Value::Null, None),
        ];
        for (firing, last, want) in cases {
            let diary = json!({
                "next_id": 1,
                "schedules": [old(firing.clone(), last)],
                "owed": [{"from": "assistant", "to": "@ada", "body": "b", "after": 7}],
            });
            fs::write(&path, serde_json::to_vec(&diary).unwrap()).unwrap();
            let loaded = Diary::load(&path).unwrap();
            let schedule = loaded.get("s1".parse().unwrap()).unwrap();
            assert_eq!(schedule.occurrence, want, "{firing}");
            assert!(!schedule.say, "old schedules still wake their seats");
            assert_eq!(loaded.owed.len(), 1);
            assert!(!loaded.owed[0].say, "old notices stay notices");
            // Saved in the new shape, and read back the same.
            loaded.save(&path).unwrap();
            let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let saved = &saved["schedules"][0];
            assert!(saved.get("firing").is_none() && saved.get("last").is_none());
            assert_eq!(Diary::load(&path).unwrap(), loaded);
        }
    }
}
