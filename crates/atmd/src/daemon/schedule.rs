//! The scheduler (scheduling design): `atm schedule ...`, and the thread that fires what comes due. A firing is a
//! stored message to its seat; this module stores it, starts the seat if it is not running, hands the firing to the
//! seat's run, tells a person when it waits for a busy seat, and settles how each firing ends. A `--say`
//! occasion instead owes a message from the seat to its recipient and is done without a firing.
//!
//! Locks: the scheduler's own is taken last, and nothing is taken or waited on under it: not the routing gate,
//! `agents`, a run's notes or the store. What the diary says is saved before it is acted on.

use super::agent::{self, now_ms, FiringEnd, FiringNotice, Firings};
use super::{
    internal, invalid_params, not_found, refused, route, schedule_check, start, Caller, Daemon,
};
use crate::schedules::{Diary, Owed, Schedule};
use crate::seats::SeatStore;
use atm_core::address::Address;
use atm_core::id::MessageId;
use atm_core::id::ScheduleId;
use atm_core::id::SeatName;
use atm_core::limits::{MAX_BODY, MAX_SCHEDULES};
use atm_core::message::{CheckResult, Firing, FiringCheck, Message};
use atm_core::procid::ProcId;
use atm_core::render::{self, FiringNow};
use atm_core::schedule::{moment, parse_at, parse_span, span_words, Cron, When};
use atm_protocol::{
    code, Occurrence, Paused, Resumed, ScheduleAddParams, ScheduleList, ScheduleListParams,
    ScheduleRmParams, ScheduleTargetParams, ScheduleView, StartParams, Status, StopSchedules, Try,
    WhenText, WireError,
};
use jiff::tz::TimeZone;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// How often the scheduler looks for what has come due: a firing to an idle seat starts within about this.
pub const LOOK_EVERY: Duration = Duration::from_millis(500);

/// A firing whose turn began this long after it was due is overdue ("late" in the scheduling design's words).
const OVERDUE_MS: u64 = 60_000;

pub struct Scheduler {
    path: PathBuf,
    state: Mutex<State>,
    /// The shortest repeat (`REPEAT_FLOOR`; shortened for tests).
    floor: Duration,
    /// The time between a firing's tries (`RETRY_GAP`; shortened for tests).
    gap: Duration,
    /// How long a firing waits for a busy seat before its person is told (`BLOCKER_TIMEOUT`, goal 7).
    busy: Duration,
}

struct State {
    diary: Diary,
    /// Firing messages handed to a run of their seat, and the run: one is handed to each run once.
    offered: HashMap<MessageId, ProcId>,
    /// Seats being started for a firing.
    starting: HashSet<String>,
    /// In-flight checks by occurrence; `true` means their result was invalidated by a pause or removal.
    checking: HashMap<(ScheduleId, u64), bool>,
}

/// A schedule's zone: a name stored once checked, or UTC should the system lose it.
pub fn zone(name: &str) -> TimeZone {
    TimeZone::get(name).unwrap_or(TimeZone::UTC)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// What one open occurrence needs done, as the diary said at a look.
struct Todo {
    id: ScheduleId,
    seat: String,
    for_: Address,
    set_by: Address,
    text: String,
    occurrence: Occurrence,
    check: Option<String>,
    check_result: Option<CheckResult>,
    say: bool,
    offered: Option<ProcId>,
}

impl Scheduler {
    pub fn open(
        path: PathBuf,
        floor: Duration,
        gap: Duration,
        busy: Duration,
    ) -> io::Result<Scheduler> {
        let diary = Diary::load(&path)?;
        Ok(Scheduler {
            path,
            state: Mutex::new(State {
                diary,
                offered: HashMap::new(),
                starting: HashSet::new(),
                checking: HashMap::new(),
            }),
            floor,
            gap,
            busy,
        })
    }

    /// A panic elsewhere while the lock was held leaves at worst a diary not yet saved; it is used as it is.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, state: &State) -> io::Result<()> {
        state.diary.save(&self.path)
    }

    /// Saves, and says so on stderr when it cannot: the next change saves again.
    fn keep(&self, state: &State) {
        if let Err(error) = self.save(state) {
            eprintln!("atmd: cannot save schedules: {error}");
        }
    }

    /// Notes `notice` from `seat` as owed, in the diary that is saved next.
    fn owe(state: &mut State, seat: &str, notice: &FiringNotice) {
        state.diary.owed.push(Owed {
            from: Address::Agent(seat.to_owned()),
            to: notice.to.clone(),
            reply_to: notice.reply_to,
            body: notice.body.clone(),
            say: false,
            skip_notice: false,
        });
    }

    /// Stores the owed messages in order, except skips refused by reach, then drops them from the diary. Only
    /// the scheduler's thread pays, and others only add to the end. A crash between the two stores a message twice.
    fn pay(&self, d: &Arc<Daemon>) {
        let owed = self.lock().diary.owed.clone();
        if owed.is_empty() {
            return;
        }
        let ctx = route::ctx(d);
        let mut paid = 0;
        for o in owed {
            let result = if o.say || o.skip_notice {
                route::scheduled_message(d, o.from, o.to, o.body, o.skip_notice)
            } else {
                let notice = FiringNotice {
                    to: o.to,
                    reply_to: o.reply_to,
                    body: o.body,
                };
                agent::tell_owed(&ctx, &o.from, notice)
            };
            if let Err(error) = result {
                eprintln!("atmd: a schedule message is still owed: {error}");
                break;
            }
            paid += 1;
        }
        let mut state = self.lock();
        let paid = paid.min(state.diary.owed.len());
        state.diary.owed.drain(..paid);
        self.keep(&state);
    }

    /// How many schedules `seat` holds, live or not.
    pub fn count(&self, seat: &str) -> usize {
        let state = self.lock();
        state
            .diary
            .schedules
            .iter()
            .filter(|s| s.seat == seat)
            .count()
    }

    /// `seat`'s live schedules.
    pub fn live(&self, seat: &str) -> Vec<ScheduleView> {
        let now = now_ms();
        let state = self.lock();
        let live = state.diary.schedules.iter();
        live.filter(|s| s.seat == seat && s.live())
            .map(|s| s.view(&zone(&s.tz), now, false))
            .collect()
    }

    /// What `atm stop` says about schedules that might start `seat` again.
    pub fn stop_line(&self, seat: &str) -> Option<StopSchedules> {
        let state = self.lock();
        let live: Vec<&Schedule> = state
            .diary
            .schedules
            .iter()
            .filter(|s| s.seat == seat && !s.say && s.live())
            .collect();
        let next = live
            .iter()
            .filter_map(|s| s.next.map(|next| (next, s.tz.clone())))
            .min_by_key(|(next, _)| *next)?;
        Some(StopSchedules {
            count: live.len(),
            next: next.0,
            tz: next.1,
        })
    }

    /// Looks once: moves the diary on, then does what each open occurrence needs.
    pub fn look(&self, d: &Arc<Daemon>) {
        let now = now_ms();
        let todo: Vec<Todo> = {
            let mut state = self.lock();
            if state.diary.advance(now, &zone) {
                self.keep(&state);
            }
            let state = &*state;
            // A paused schedule's firing is neither stored, handed on nor started for; one already in a turn ends
            // as usual. Between tries there is nothing to do.
            let open = state
                .diary
                .schedules
                .iter()
                .filter(|s| !s.paused)
                .filter_map(|s| {
                    let occurrence = s
                        .open()
                        .filter(|o| !matches!(o.status, Status::ToRetry { .. }))?
                        .clone();
                    let offered = occurrence
                        .status
                        .attempt()
                        .and_then(|t| state.offered.get(&t.message).copied());
                    Some(Todo {
                        id: s.id,
                        seat: s.seat.clone(),
                        for_: s.for_.clone(),
                        set_by: s.set_by.clone(),
                        text: s.text.clone(),
                        check: s.check.clone(),
                        check_result: s.check_result.clone(),
                        say: s.say,
                        occurrence,
                        offered,
                    })
                });
            open.collect()
        };
        for todo in todo {
            // The firing is admitted when it is stored, not when its turn eventually starts. Each
            // admission path checks eligibility under the routing gate (which people updates hold),
            // after `store_firing` checks for an already-stored message so crash recovery keeps an
            // already-admitted firing even if access was revoked since.
            if todo.occurrence.status == Status::Checking {
                self.start_check(d, todo);
                continue;
            }
            if todo.say {
                self.store_text(d, &todo);
                continue;
            }
            if let Err(error) = self.see_to(d, &todo, now) {
                eprintln!("atmd: schedule {}: {error}", todo.id);
            }
        }
        self.pay(d);
    }

    fn start_check(&self, d: &Arc<Daemon>, todo: Todo) {
        let key = (todo.id, todo.occurrence.due);
        let admitted = d.router().synchronized(|| {
            if let Err(error) = Self::eligible(d, &todo) {
                if let Err(save) = self.skip(&todo, &error.message) {
                    eprintln!("atmd: cannot skip schedule {}: {save}", todo.id);
                }
                return false;
            }
            let mut state = self.lock();
            let wanted = state
                .diary
                .get(key.0)
                .filter(|s| !s.paused)
                .and_then(Schedule::open)
                .is_some_and(|o| o.due == key.1 && o.status == Status::Checking);
            if !wanted
                || state.checking.len() >= schedule_check::MAX_RUNNING
                || state.checking.contains_key(&key)
            {
                return false;
            }
            // Persist checking before starting a command that may have side effects. A failed
            // write defers this check, never the scheduler's other messages or ordinary firings.
            if let Err(error) = self.save(&state) {
                eprintln!("atmd: cannot save checking state for {}: {error}", key.0);
                return false;
            }
            state.checking.insert(key, false);
            true
        });
        if !admitted {
            return;
        }
        let d = Arc::clone(d);
        let spawned = thread::Builder::new().spawn(move || {
            let result = match todo.check {
                Some(command) => schedule_check::run(&d, &todo.seat, command),
                None => CheckResult::unavailable("the schedule has no check command"),
            };
            d.schedules().checked(key, result);
        });
        if let Err(error) = spawned {
            eprintln!("atmd: cannot start check worker for {}: {error}", key.0);
            self.checked(
                key,
                CheckResult::unavailable("cannot start the check worker"),
            );
        }
    }

    fn checked(&self, key: (ScheduleId, u64), result: CheckResult) {
        let mut state = self.lock();
        if state.checking.remove(&key) != Some(false) {
            return;
        }
        if state
            .diary
            .get_mut(key.0)
            .is_some_and(|s| s.finish_check(key.1, result))
        {
            state.diary.sweep();
            self.keep(&state);
        }
    }

    /// Whether `todo`'s person still allows its seat to act for them. Admission calls it under the
    /// routing gate, which people updates hold, and keeps the gate until the admission is durable.
    fn eligible(d: &Daemon, todo: &Todo) -> Result<(), WireError> {
        match &todo.for_ {
            Address::Person(name) => d.people().schedule_zone(name, &todo.seat).map(drop),
            _ => Ok(()),
        }
    }

    /// Store the skip and what it owes the setter in the same diary write.
    fn skip(&self, todo: &Todo, why: &str) -> io::Result<()> {
        let mut state = self.lock();
        let mut diary = state.diary.clone();
        let Some(schedule) = diary.get_mut(todo.id).filter(|s| !s.paused) else {
            return Ok(());
        };
        if !schedule
            .open()
            .is_some_and(|o| o.due == todo.occurrence.due && o.status == todo.occurrence.status)
        {
            return Ok(());
        }
        schedule.close(|late_ms| Status::Failed {
            why: format!("skipped: {why}"),
            late_ms,
        });
        diary.owed.push(Owed {
            from: Address::Agent(todo.seat.clone()),
            to: todo.set_by.clone(),
            reply_to: None,
            body: format!("Skipped {}: {why}", todo.id),
            say: false,
            skip_notice: true,
        });
        diary.save(&self.path)?;
        state.diary = diary;
        Ok(())
    }

    /// `--say` owes a message instead of starting a turn; with a check, include its finding.
    fn store_text(&self, d: &Daemon, todo: &Todo) {
        d.router().synchronized(|| self.store_text_gated(d, todo));
    }

    fn store_text_gated(&self, d: &Daemon, todo: &Todo) {
        if let Err(error) = Self::eligible(d, todo) {
            if let Err(save) = self.skip(todo, &error.message) {
                eprintln!("atmd: cannot skip schedule {}: {save}", todo.id);
            }
            return;
        }
        let mut state = self.lock();
        let mut diary = state.diary.clone();
        let Some(schedule) = diary.get_mut(todo.id).filter(|s| !s.paused) else {
            return;
        };
        if !schedule.open().is_some_and(|o| {
            o.due == todo.occurrence.due && o.status == (Status::Due { number: 1 })
        }) {
            return;
        }
        let body = schedule.check_result.as_ref().map_or_else(
            || todo.text.clone(),
            |result| render::checked_text(&todo.text, result),
        );
        schedule.close(|_| Status::Done { late_ms: 0 });
        diary.owed.push(Owed {
            from: Address::Agent(todo.seat.clone()),
            to: todo.for_.clone(),
            reply_to: None,
            body,
            say: true,
            skip_notice: false,
        });
        diary.sweep();
        // Leave the occurrence due unless the message is durably owed; otherwise a restart could resend it.
        if let Err(error) = diary.save(&self.path) {
            eprintln!("atmd: cannot save scheduled text for {}: {error}", todo.id);
            return;
        }
        state.diary = diary;
    }

    fn see_to(&self, d: &Arc<Daemon>, todo: &Todo, now: u64) -> io::Result<()> {
        let message = match todo.occurrence.status.attempt() {
            Some(attempt) => d.store().get(&attempt.message),
            None => self.store_firing(d, todo)?,
        };
        let Some(message) = message else {
            return Ok(());
        };
        // Only the end of its turn settles a firing: a reply the seat sent it in mid-turn does not (the end is
        // saved in the diary before the answer is stored, so a restart between the two reads the end again).
        // Running, and busy: in a turn, or held after an interrupt (the chief, Q8).
        let (running, busy) = match d.router().agent(&todo.seat) {
            Some(handle) if !handle.gone() => {
                if todo.offered != Some(handle.run()) {
                    // Noted before the worker can see it: it clears the note if it lets the firing go.
                    self.lock().offered.insert(message.id, handle.run());
                    if !handle.offer_firing(&message) {
                        self.lock().offered.remove(&message.id);
                    }
                }
                (true, handle.busy_for(&message.id, d.store()))
            }
            _ => (false, false),
        };
        if !running {
            let agent = todo
                .seat
                .parse()
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            match d.registry().get(&agent)? {
                None => self.start(d, &todo.seat),
                // Running with no thread to give it messages: a harness with no delivery, or delivery that stopped
                // while the agent lives on. Nothing will take the firing: a failed try.
                Some(_) => self.no_delivery(d, &agent),
            }
        }
        // Counted from when it was due (design goal 7).
        let o = &todo.occurrence;
        let waited = now >= o.due.saturating_add(millis(self.busy));
        let person = matches!(todo.for_, Address::Person(_));
        let in_hand = matches!(o.status, Status::InHand { .. });
        if busy && person && waited && !o.told && !in_hand {
            let tz = self.tz_of(todo.id);
            let due = moment(o.due, &tz, now);
            let body = render::busy(&todo.id.to_string(), &due, &todo.seat, &todo.text);
            let notice = FiringNotice {
                to: todo.for_.clone(),
                reply_to: None,
                body,
            };
            // Marked and owed in one save, then told.
            let mut state = self.lock();
            if let Some(o) = state
                .diary
                .by_message_mut(&message.id)
                .and_then(Schedule::open_mut)
            {
                o.told = true;
                Self::owe(&mut state, &todo.seat, &notice);
                self.save(&state)?;
            }
            drop(state);
            self.pay(d);
        }
        Ok(())
    }

    fn tz_of(&self, id: ScheduleId) -> TimeZone {
        let state = self.lock();
        zone(state.diary.get(id).map_or("UTC", |s| s.tz.as_str()))
    }

    /// Stores this try's message, once: one already stored for the same occasion and try (atmd stopped between
    /// storing it and noting it) is used again. Noted in the diary before it is handed on.
    fn store_firing(&self, d: &Arc<Daemon>, todo: &Todo) -> io::Result<Option<Message>> {
        let Status::Due { number } = todo.occurrence.status else {
            return Ok(None);
        };
        let due = todo.occurrence.due;
        if todo.check.is_some() {
            let state = self.lock();
            let wanted = state
                .diary
                .get(todo.id)
                .filter(|s| !s.paused)
                .and_then(Schedule::open)
                .is_some_and(|o| o.due == due && o.status == (Status::Due { number }));
            if !wanted {
                return Ok(None);
            }
            // Save the result before storing this try, so recovery can't rerun a check whose
            // first firing already carries a result. An ordinary firing keeps its usual path.
            self.save(&state)?;
        }
        let mark = Firing {
            schedule: todo.id,
            for_: todo.for_.clone(),
            due,
            attempt: number,
            check: todo
                .check
                .clone()
                .zip(todo.check_result.clone())
                .map(|(command, result)| FiringCheck { command, result }),
        };
        let seat = Address::Agent(todo.seat.clone());
        let stored = d.router().store_firing(
            d.store(),
            todo.set_by.clone(),
            seat,
            todo.text.clone(),
            mark,
            || Self::eligible(d, todo),
        )?;
        let message = match stored {
            Ok(message) => message,
            Err(error) => {
                self.skip(todo, &error.message)?;
                return Ok(None);
            }
        };
        let mut state = self.lock();
        let noted = state.diary.get_mut(todo.id).and_then(Schedule::open_mut);
        match noted {
            Some(o) if o.due == due && o.status == (Status::Due { number }) => {
                let message_id = message.id;
                o.status = Status::Waiting {
                    attempt: Try {
                        number,
                        message: message_id,
                    },
                };
                self.save(&state)?;
                Ok(Some(message))
            }
            // Ended or moved on meanwhile (removed, stopped).
            _ => Ok(None),
        }
    }

    /// Starts `seat` from its `seat.toml` alone, on a thread of its own so a slow start holds up nobody. A start
    /// that fails is a failed try for each firing waiting for it.
    fn start(&self, d: &Arc<Daemon>, seat: &str) {
        if !self.lock().starting.insert(seat.to_owned()) {
            return;
        }
        let d = Arc::clone(d);
        let seat = seat.to_owned();
        let spawned = thread::Builder::new().spawn({
            let seat = seat.clone();
            move || {
                let started = start_seat(&d, &seat);
                d.schedules().lock().starting.remove(&seat);
                if let Err(why) = started {
                    eprintln!("atmd: starting {seat} for a schedule: {why}");
                    d.schedules().cannot_take(&seat, &why, true);
                }
            }
        });
        if let Err(error) = spawned {
            eprintln!("atmd: cannot start {seat}: {error}");
            self.lock().starting.remove(&seat);
        }
    }

    /// `seat` is running, but not able to take messages: checked again under its claim, so not while it is being
    /// started or stopped.
    fn no_delivery(&self, d: &Arc<Daemon>, seat: &atm_core::id::AgentId) {
        let Some(_claim) = d.claim(seat) else {
            return;
        };
        let handled = d.router().agent(seat).is_some_and(|handle| !handle.gone());
        if !handled && matches!(d.registry().get(seat), Ok(Some(_))) {
            let why = format!("{seat} is running but cannot be given messages");
            self.cannot_take(seat, &why, false);
        }
    }

    /// Nothing can give `seat` its firings, or read their ends: a failed try for each stored one, whatever its
    /// stage (a delivery that stopped after the turn began leaves it with nobody to see it end). Notices are
    /// owed, and stored by the next look.
    fn cannot_take(&self, seat: &str, why: &str, start_failed: bool) {
        // The seat can read its notices in history even when they're addressed to a person.
        let safe = start_failed.then(|| {
            format!("{seat} could not be started; the owner can see why in atm schedule list")
        });
        let reason = safe.as_deref().unwrap_or(why);
        let now = now_ms();
        let mut state = self.lock();
        let gap = millis(self.gap);
        let mut notices = Vec::new();
        for s in state.diary.schedules.iter_mut().filter(|s| s.seat == seat) {
            let Some(attempt) = s.open().and_then(|o| o.status.with_seat()).cloned() else {
                continue;
            };
            if s.failed_try(reason, now, gap) {
                s.start_failure = start_failed.then(|| why.to_owned());
                notices.push(FiringNotice {
                    to: s.for_.clone(),
                    reply_to: Some(attempt.message),
                    body: render::failed(&s.id.to_string(), seat, reason, &s.text),
                });
            }
        }
        for notice in &notices {
            Self::owe(&mut state, seat, notice);
        }
        self.keep(&state);
    }

    pub fn add(
        &self,
        d: &Arc<Daemon>,
        caller: &Caller,
        p: ScheduleAddParams,
    ) -> Result<ScheduleView, WireError> {
        caller.authorize_schedule_change()?;
        let from = caller.address();
        let seat = match caller {
            Caller::Person(_) => p
                .seat
                .ok_or_else(|| invalid_params("name the seat: atm schedule add SEAT ..."))?,
            Caller::Agent(record, _) => {
                let own = record.seat.as_ref().ok_or_else(|| refused(THROWAWAY))?;
                if p.seat.as_ref().is_some_and(|name| name != own.as_str()) {
                    return Err(refused(
                        "a seat adds schedules only for itself: leave out the seat",
                    ));
                }
                own.to_string()
            }
        };
        let for_ = match (p.for_, caller) {
            (Some(text), _) => {
                let bare = text.strip_prefix('@').unwrap_or(&text);
                if bare.split_once('@').is_some_and(|(name, install)| {
                    atm_core::registry::valid_id(name) && atm_core::registry::valid_id(install)
                }) {
                    return Err(refused(format!("a schedule is for a person or an agent in this install; {text} is in another one")));
                }
                text.parse::<Address>().map_err(invalid_params)?
            },
            (None, Caller::Person(_)) => from.clone(),
            (None, Caller::Agent(..)) => {
                return Err(invalid_params(
                    "say who the schedule is for, with --for: the person or agent who asked, as named on the \
                     line that began their message (@NAME for a person)",
                ))
            }
        };
        // A known person's name needs its @. Any other bare name may be an agent.
        if let Address::Agent(name) = &for_ {
            let known = crate::procid::own_login().as_ref() == Some(name)
                || matches!(caller, Caller::Person(me) if me.as_str() == name)
                || d.people().is_listed(name)
                || d.seen().knows(name);
            if known {
                return Err(refused(format!(
                    "did you mean @{name}? A bare name is an agent"
                )));
            }
        }
        let person_zone = match &for_ {
            Address::Group(_) => {
                return Err(refused(
                    "a schedule is for a person or an agent, not a group",
                ))
            }
            Address::Person(name) => d.people().schedule_zone(name, &seat)?,
            Address::Agent(_) => None,
            Address::Remote(_) => {
                return Err(refused("a schedule is for a person or an agent here"))
            }
        };
        if for_ == Address::Agent(seat.clone()) {
            return Err(refused(format!(
                "a schedule cannot send to its own seat {seat}: name who it is for"
            )));
        }
        // Under the seat's claim from here until the schedule is in the diary, as `seat rm` counts schedules under
        // it: a seat cannot be removed between the check that it exists and the schedule's adding.
        let claim = claim_soon(d, &seat)?;
        let seats = SeatStore::new(d.config().paths.clone());
        let name: SeatName = seat
            .parse()
            .map_err(|_| not_found(format!("no seat '{seat}'")))?;
        if !seats.exists(&name) {
            let running = d
                .registry()
                .get(&(&name).into())
                .map_err(internal)?
                .is_some();
            return Err(if running {
                refused(format!(
                    "{seat} is a throwaway agent, not a seat: schedules are for seats"
                ))
            } else {
                not_found(format!("no seat '{seat}'"))
            });
        }
        let config = seats.load_config(&name).map_err(internal)?;
        if let Some(cmd) = &p.check {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(invalid_params(
                    "--check needs a nonempty command without NUL bytes",
                ));
            }
            if config.dir.is_none() {
                return Err(refused(format!(
                    "{seat}'s check needs a working folder; set one with: atm seat update {seat} --dir PATH"
                )));
            }
        }
        if !p.say && config.dir.is_none() {
            return Err(refused(format!(
                "{seat}'s seat.toml names no working folder, and atmd may have to start it with nobody there; \
                 set one with: atm seat update {seat} --dir PATH"
            )));
        }
        if p.text.trim().is_empty() {
            return Err(invalid_params("a schedule needs a text"));
        }
        if p.text.len() > MAX_BODY {
            return Err(invalid_params(format!(
                "the text is {} bytes; the most is {MAX_BODY}",
                p.text.len()
            )));
        }
        let tz_name = match p.tz.or(person_zone) {
            Some(name) => name,
            None => TimeZone::system()
                .iana_name()
                .map(str::to_owned)
                .ok_or_else(|| refused("atmd cannot name its machine's time zone: give --tz"))?,
        };
        let tz = TimeZone::get(&tz_name)
            .map_err(|_| invalid_params(format!("unknown time zone '{tz_name}'")))?;
        let now = now_ms();
        let when = match &p.when {
            WhenText::At(text) => When::Once(parse_at(text, &tz, now).map_err(invalid_params)?),
            WhenText::In(text) => {
                When::Once(now.saturating_add(parse_span(text).map_err(invalid_params)?))
            }
            WhenText::Every(text) => {
                let ms = parse_span(text).map_err(invalid_params)?;
                if ms < millis(self.floor) {
                    return Err(refused(format!(
                        "a repeat must be at least {} apart",
                        span_words(millis(self.floor))
                    )));
                }
                When::Every { ms, from: now }
            }
            WhenText::Cron(text) => {
                let cron: Cron = text.parse().map_err(invalid_params)?;
                When::Cron(cron.to_string())
            }
        };
        let next = match when.next_after(now, &tz) {
            Some(next) => next,
            None if matches!(when, When::Once(_)) => {
                return Err(refused(format!(
                    "{} is in the past",
                    moment(
                        match when {
                            When::Once(at) => at,
                            _ => now,
                        },
                        &tz,
                        now
                    )
                )))
            }
            None => return Err(refused("that cron expression never comes due")),
        };
        let schedule = |id| Schedule {
            id,
            seat: seat.clone(),
            for_: for_.clone(),
            set_by: from.clone(),
            set_at: now,
            when,
            tz: tz_name.clone(),
            text: p.text.clone(),
            say: p.say,
            check: p.check,
            paused: false,
            next: Some(next),
            occurrence: None,
            check_result: None,
            start_failure: None,
        };
        let view = {
            let mut state = self.lock();
            let held = state.diary.schedules.iter().filter(|s| s.seat == seat);
            if held.count() >= MAX_SCHEDULES {
                return Err(refused(format!(
                    "{seat} already holds {MAX_SCHEDULES} schedules: remove one first"
                )));
            }
            let id = state.diary.add(schedule).map_err(internal)?;
            if let Err(error) = self.save(&state) {
                state.diary.remove(id);
                return Err(internal(format!("cannot save the schedule: {error}")));
            }
            let added = state.diary.get(id).ok_or_else(|| internal("lost"))?;
            added.view(&tz, now, matches!(caller, Caller::Person(_)))
        };
        drop(claim);
        // A confirmation when a seat sets one for a person, unless during a firing's turn (goal 5's receipt).
        let confirm = matches!(caller, Caller::Agent(..))
            && matches!(for_, Address::Person(_))
            && !in_a_firing(d, &seat);
        if confirm {
            let when = format!("{} ({tz_name})", view.words);
            let body =
                render::confirmation(&view.id, &when, &moment(next, &tz, now), &seat, &p.text);
            let notice = FiringNotice {
                to: for_,
                reply_to: None,
                body,
            };
            if let Err(error) = agent::tell(&route::ctx(d), &from, notice) {
                eprintln!("atmd: confirmation for {}: {error}", view.id);
            }
        }
        Ok(view)
    }

    pub fn list(&self, caller: &Caller, p: ScheduleListParams) -> Result<ScheduleList, WireError> {
        caller.authorize_schedule_list(p.seat.as_deref())?;
        let own = own_schedules(caller)?;
        if let (Some(own), Some(requested)) = (own, &p.seat) {
            if own.as_str() != requested {
                return Err(caller.other_schedules_refusal());
            }
        }
        let now = now_ms();
        let state = self.lock();
        let shown = state.diary.schedules.iter().filter(|s| {
            p.seat.as_ref().is_none_or(|seat| &s.seat == seat)
                && own.is_none_or(|own| s.seat == own.as_str())
        });
        let for_person = matches!(caller, Caller::Person(_));
        Ok(ScheduleList {
            schedules: shown
                .map(|s| s.view(&zone(&s.tz), now, for_person))
                .collect(),
        })
    }

    pub fn rm(
        &self,
        d: &Daemon,
        caller: &Caller,
        p: ScheduleRmParams,
    ) -> Result<ScheduleView, WireError> {
        caller.authorize_schedule_change()?;
        let id =
            p.id.parse()
                .map_err(|_| not_found(format!("no schedule '{}'", p.id)))?;
        self.change(d, caller, Target::Id(id), |diary, _| {
            let removed = diary
                .remove(id)
                .ok_or_else(|| not_found(format!("no schedule '{id}'")))?;
            Ok(removed.view(
                &zone(&removed.tz),
                now_ms(),
                matches!(caller, Caller::Person(_)),
            ))
        })
    }

    /// The argument to pause/resume can be either a schedule id or a seat name.
    fn target(&self, d: &Daemon, text: &str) -> Result<Target, WireError> {
        let name: SeatName = text
            .parse()
            .map_err(|_| not_found(format!("no schedule or seat '{text}'")))?;
        let exists = SeatStore::new(d.config().paths.clone()).exists(&name);
        let state = self.lock();
        if let Some(id) = text
            .parse()
            .ok()
            .filter(|id| state.diary.get(*id).is_some())
        {
            if exists || state.diary.schedules.iter().any(|s| s.seat == text) {
                return Err(refused(format!(
                    "'{text}' is both a schedule's id and a seat's name: it is ambiguous"
                )));
            }
            return Ok(Target::Id(id));
        }
        Ok(Target::Seat(name))
    }

    /// Schedule IDs are never recycled, and each belongs to one seat throughout its lifetime. A seat can change
    /// its own schedules, a `manage` seat also those below it, and a person any. That seat's claim is held across
    /// the commit, with the diary lock taken last. Check before claiming, so the caller never waits on a seat it
    /// may not change, and again once claimed, holding the tree steady until the change is saved.
    fn change<T>(
        &self,
        d: &Daemon,
        caller: &Caller,
        target: Target,
        apply: impl FnOnce(&mut Diary, Vec<ScheduleId>) -> Result<T, WireError>,
    ) -> Result<T, WireError> {
        let (seat, _) = Self::schedules_for(&self.lock(), &target)?;
        let name = seat.parse().map_err(internal)?;
        {
            let _tree = d.lock_seat_tree();
            authorize_change(d, caller, &name)?;
        }
        let _claim = claim_soon(d, &seat)?;
        let _tree = d.lock_seat_tree();
        authorize_change(d, caller, &name)?;
        let mut state = self.lock();
        let (_, ids) = Self::schedules_for(&state, &target)?;
        let mut diary = state.diary.clone();
        let result = apply(&mut diary, ids)?;
        diary.save(&self.path).map_err(internal)?;
        for (&(id, _), discarded) in &mut state.checking {
            if diary.get(id).is_none_or(|s| s.paused) {
                *discarded = true;
            }
        }
        state.diary = diary;
        Ok(result)
    }

    /// The seat `target` names and the existing schedules it selects.
    fn schedules_for(
        state: &State,
        target: &Target,
    ) -> Result<(String, Vec<ScheduleId>), WireError> {
        let of = |seat: &str| -> Vec<ScheduleId> {
            let all = state.diary.schedules.iter();
            all.filter(|s| s.seat == seat).map(|s| s.id).collect()
        };
        let (seat, ids) = match target {
            Target::Id(id) => {
                let found = state.diary.get(*id);
                let s = found.ok_or_else(|| not_found(format!("no schedule '{id}'")))?;
                (s.seat.clone(), vec![s.id])
            }
            Target::Seat(name) => (name.to_string(), of(name.as_str())),
        };
        if ids.is_empty() {
            return Err(not_found(format!(
                "no schedule '{seat}', and no seat by that name holds any"
            )));
        }
        Ok((seat, ids))
    }

    pub fn pause(
        &self,
        d: &Daemon,
        caller: &Caller,
        p: ScheduleTargetParams,
    ) -> Result<Paused, WireError> {
        caller.authorize_schedule_change()?;
        self.change(d, caller, self.target(d, &p.target)?, |diary, ids| {
            for id in &ids {
                if let Some(s) = diary.get_mut(*id) {
                    s.paused = true;
                }
            }
            Ok(Paused {
                paused: ids.into_iter().map(String::from).collect(),
            })
        })
    }

    pub fn resume(
        &self,
        d: &Daemon,
        caller: &Caller,
        p: ScheduleTargetParams,
    ) -> Result<Resumed, WireError> {
        caller.authorize_schedule_change()?;
        self.change(d, caller, self.target(d, &p.target)?, |diary, ids| {
            let now = now_ms();
            let mut resumed = Resumed {
                resumed: Vec::new(),
                fired: Vec::new(),
            };
            for id in ids {
                let Some(s) = diary.get_mut(id).filter(|s| s.paused) else {
                    continue;
                };
                if s.resume(now, &zone(&s.tz)) {
                    resumed.fired.push(id.to_string());
                }
                resumed.resumed.push(id.to_string());
            }
            diary.advance(now, &zone);
            Ok(resumed)
        })
    }
}

/// Starts `seat` as `atm start --seat NAME` would with nothing else given: everything from its `seat.toml`, and
/// nothing granted that a person starting it would not grant. Already running, or being started or stopped by
/// someone else: not a failure; the next look hands the firing on.
fn start_seat(d: &Arc<Daemon>, seat: &str) -> Result<(), String> {
    let config = SeatStore::new(d.config().paths.clone())
        .load_config(
            &seat
                .parse()
                .map_err(|_| format!("invalid seat name {seat}"))?,
        )
        .map_err(|error| format!("{seat}'s seat.toml cannot be read: {error}"))?;
    if config.dir.is_none() {
        return Err(format!("{seat}'s seat.toml names no working folder"));
    }
    let params = StartParams {
        id: None,
        harness: None,
        model: None,
        effort: None,
        // The seat's own `dir` replaces it.
        dir: d.config().host_home.clone(),
        wrapper: Vec::new(),
        args: Vec::new(),
        manage: false,
        sandbox: Default::default(),
        seat: Some(seat.to_owned()),
        dir_explicit: false,
        auth_explicit: false,
        manage_explicit: None,
    };
    // Asked again once the seat is claimed: a stop, a pause or a remove that came after the look that asked for
    // this start has ended the firing, and the seat stays stopped.
    let still = || {
        let state = d.schedules().lock();
        state.diary.schedules.iter().any(|s| {
            s.seat == seat
                && !s.paused
                && s.open()
                    .is_some_and(|o| !matches!(o.status, Status::Checking | Status::ToRetry { .. }))
        })
    };
    match start::start_when(d, None, params, &still) {
        Ok(_) => Ok(()),
        Err(error) if error.code == code::CONFLICT => Ok(()),
        Err(error) => Err(format!("{seat} could not be started: {}", error.message)),
    }
}

/// Claims `seat`, waiting a little if it is being started or stopped: a start holds its claim about half a second.
fn claim_soon<'a>(d: &'a Daemon, seat: &str) -> Result<super::Claim<'a>, WireError> {
    for _ in 0..100 {
        if let Some(claim) = d.claim(seat) {
            return Ok(claim);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(WireError::new(
        code::CONFLICT,
        format!("{seat} is busy being started, stopped or changed: try again"),
    ))
}

/// `seat` is in a firing's turn: given a firing it has not yet answered.
fn in_a_firing(d: &Daemon, seat: &str) -> bool {
    d.router()
        .agent(seat)
        .and_then(|handle| handle.firing())
        .is_some()
}

enum Target {
    Id(ScheduleId),
    Seat(SeatName),
}

const THROWAWAY: &str = "a throwaway agent cannot have schedules: they are for seats";

/// The caller holds the tree lock so it can rely on this check until its mutation commits.
fn authorize_change(d: &Daemon, caller: &Caller, name: &SeatName) -> Result<(), WireError> {
    let Caller::Agent(record, _) = caller else {
        return Ok(());
    };
    let own = record
        .seat
        .as_ref()
        .ok_or_else(|| refused("a throwaway agent cannot change schedules: they are for seats"))?;
    if own == name {
        return Ok(());
    }
    if !caller.can_manage() {
        return Err(refused("a seat changes only its own schedules"));
    }
    if SeatStore::new(d.config().paths.clone()).is_above(own, name) {
        Ok(())
    } else {
        Err(refused(format!("{name} is not below you")))
    }
}

/// For list, a non-manage seat sees only its own. People and `manage` agents still see every schedule.
fn own_schedules(caller: &Caller) -> Result<Option<&SeatName>, WireError> {
    match caller {
        Caller::Agent(record, _) if !caller.can_manage() => record
            .seat
            .as_ref()
            .map(Some)
            .ok_or_else(|| refused(THROWAWAY)),
        _ => Ok(None),
    }
}

/// Runs the scheduler's looks for the life of the daemon.
pub fn run(d: &Arc<Daemon>) {
    let d = Arc::clone(d);
    let spawned = thread::Builder::new().spawn(move || loop {
        d.schedules().look(&d);
        thread::sleep(LOOK_EVERY);
    });
    if let Err(error) = spawned {
        eprintln!("atmd: the scheduler could not start: {error}");
    }
}

impl State {
    fn wanted(&mut self, id: MessageId) -> bool {
        let wanted = self.diary.schedules.iter().any(|s| {
            !s.paused
                && s.open()
                    .and_then(|o| o.status.with_seat())
                    .is_some_and(|t| t.message == id)
        });
        if !wanted {
            // Handed on again by a later look, if it is wanted again (a resume).
            self.offered.remove(&id);
        }
        wanted
    }
}

impl Firings for Scheduler {
    fn wanted(&self, message: &Message) -> bool {
        self.lock().wanted(message.id)
    }

    fn taken(&self, message: &Message) {
        let mut state = self.lock();
        if let Some(o) = state
            .diary
            .by_message_mut(&message.id)
            .and_then(Schedule::open_mut)
        {
            if let Status::Waiting { attempt } = &o.status {
                o.status = Status::InHand {
                    attempt: attempt.clone(),
                    taken: now_ms(),
                };
                self.keep(&state);
            }
        }
    }

    fn ended(
        &self,
        message: &Message,
        text: &str,
        error: Option<&str>,
        by: Option<&Address>,
        cost: Option<f64>,
    ) -> FiringEnd {
        let failed = by.is_none() && (error.is_some() || text.trim().is_empty());
        let mut state = self.lock();
        state.offered.remove(&message.id);
        let Some(s) = state.diary.by_message_mut(&message.id) else {
            // Its schedule was removed, or has moved on to a later try (an end read again after a restart): a
            // failure there is not worth a word, an answer still goes to its `for`.
            return if failed {
                FiringEnd::Nothing
            } else {
                FiringEnd::AsUsual
            };
        };
        if s.open()
            .is_some_and(|o| matches!(o.status, Status::ToRetry { .. }))
        {
            // This try's end was settled already.
            return FiringEnd::Nothing;
        }
        let (end, notice) = if let Some(by) = by {
            s.close(|late_ms| Status::Interrupted { late_ms });
            let notice = FiringNotice {
                to: s.for_.clone(),
                reply_to: Some(message.id),
                body: render::interrupted(&s.seat, &by.to_string()),
            };
            (FiringEnd::Nothing, Some(notice))
        } else if failed {
            let why = error.unwrap_or("its turn ended with no text");
            let notice = s
                .failed_try(why, now_ms(), millis(self.gap))
                .then(|| FiringNotice {
                    to: s.for_.clone(),
                    reply_to: Some(message.id),
                    body: render::failed(&s.id.to_string(), &s.seat, why, &s.text),
                });
            (FiringEnd::Nothing, notice)
        } else {
            s.close(|late_ms| Status::Done { late_ms });
            (FiringEnd::AsUsual, None)
        };
        if let Some(o) = s.occurrence.as_mut().filter(|o| !o.status.open()) {
            o.cost = cost;
        }
        if let Some(notice) = notice {
            // Owed in the same save as the end: a reply in mid-turn must not stand for it.
            let seat = s.seat.clone();
            Self::owe(&mut state, &seat, &notice);
        }
        state.diary.sweep();
        self.keep(&state);
        end
    }

    fn gone(&self, seat: &str, stopped: bool, held: &[MessageId]) {
        let now = now_ms();
        let gap = millis(self.gap);
        let mut state = self.lock();
        let mut notices = Vec::new();
        for s in state.diary.schedules.iter_mut().filter(|s| s.seat == seat) {
            let Some(status) = s.open().map(|o| o.status.clone()) else {
                continue;
            };
            let message = status.attempt().map(|t| t.message);
            if stopped {
                // Ended there, not tried again: atmd would start the seat minutes after a person stopped it.
                s.close(|late_ms| Status::Stopped { late_ms });
                notices.push(FiringNotice {
                    to: s.for_.clone(),
                    reply_to: message,
                    body: render::stopped(seat),
                });
            } else if status.with_seat().is_some() {
                // Held by the run or still waiting for it (an exit before it was handed on): a failed try either
                // way, so a seat that keeps exiting cannot hold a firing for ever.
                let why = format!("{seat} exited");
                if s.failed_try(&why, now, gap) {
                    notices.push(FiringNotice {
                        to: s.for_.clone(),
                        reply_to: message,
                        body: render::failed(&s.id.to_string(), seat, &why, &s.text),
                    });
                }
            }
        }
        for id in held {
            state.offered.remove(id);
        }
        for notice in &notices {
            Self::owe(&mut state, seat, notice);
        }
        state.diary.sweep();
        self.keep(&state);
    }

    fn now(&self, message: &Message) -> Option<FiringNow> {
        let mark = message.firing.as_ref()?;
        let now = now_ms();
        let state = self.lock();
        let s = state.diary.get(mark.schedule);
        let tz_name = s.map_or("UTC", |s| s.tz.as_str());
        let tz = zone(tz_name);
        let late = now.saturating_sub(mark.due);
        let told = s
            .and_then(Schedule::open)
            .is_some_and(|o| o.told && o.status.attempt().is_some_and(|t| t.message == message.id));
        Some(FiringNow {
            due: format!("{} ({tz_name})", moment(mark.due, &tz, now)),
            overdue: (late > OVERDUE_MS).then(|| span_words(late / OVERDUE_MS * OVERDUE_MS)),
            told,
        })
    }

    fn lines(&self, seat: &str) -> Vec<String> {
        self.live(seat)
            .into_iter()
            .map(|view| {
                let tz = zone(&view.tz);
                let next = view
                    .next
                    .map(|next| format!(", next {}", moment(next, &tz, now_ms())))
                    .unwrap_or_default();
                let condition = view
                    .check
                    .as_ref()
                    .map(|cmd| format!("if {}  ", render::check_command(cmd)))
                    .unwrap_or_default();
                let mode = if view.say { "says " } else { "" };
                format!(
                    "{} for {}, {} ({}){next}: {condition}{mode}{}",
                    view.id,
                    view.for_,
                    view.words,
                    view.tz,
                    render::gist(&view.text)
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: Duration = Duration::from_millis(300);

    /// A scheduler whose one schedule's occurrence, in hand, is try `attempt`, message m9.
    fn scheduler(attempt: u32) -> (tempfile::TempDir, Scheduler, Message) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("schedules.json");
        let s = Scheduler::open(path, Duration::from_secs(60), GAP, GAP).unwrap();
        {
            let mut state = s.lock();
            state
                .diary
                .add(|id| Schedule {
                    id,
                    seat: "assistant".into(),
                    for_: Address::Person("ada".into()),
                    set_by: Address::Person("ada".into()),
                    set_at: 0,
                    when: When::Once(1_000),
                    tz: "UTC".into(),
                    text: "check the oven".into(),
                    say: false,
                    check: None,
                    check_result: None,
                    start_failure: None,
                    paused: false,
                    next: None,
                    occurrence: Some(Occurrence {
                        due: 1_000,
                        told: false,
                        cost: None,
                        status: Status::InHand {
                            attempt: Try {
                                number: attempt,
                                message: "m9".parse().unwrap(),
                            },
                            taken: 1_100,
                        },
                    }),
                })
                .unwrap();
        }
        let message = Message {
            via_channel: None,
            origin: None,
            id: "m9".parse().unwrap(),
            from: Address::Person("ada".into()),
            to: Address::Agent("assistant".into()),
            body: "check the oven".into(),
            reply_to: None,
            also_answers: Vec::new(),
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            edits: None,
            withdrawn: false,
            images: Vec::new(),
            files: Vec::new(),
            firing: Some(Firing {
                schedule: "s1".parse().unwrap(),
                for_: Address::Person("ada".into()),
                due: 1_000,
                attempt,
                check: None,
            }),
            at: 1_000,
            sent_at: None,
        };
        (home, s, message)
    }

    fn person() -> Caller {
        Caller::Person("ada".parse().unwrap())
    }

    /// A firing, `--say` text or check command that the look read before a revocation is admitted only if
    /// the person still allows it when it is stored or saved as running: here the assistant was revoked in between.
    #[test]
    fn a_revocation_after_the_look_check_stops_the_store() {
        for (say, checking) in [(false, false), (true, false), (false, true)] {
            let (home, scheduler, _) = scheduler(1);
            std::fs::write(
                home.path().join("people.json"),
                r#"{"fixture-person":{"reach":["assistant"]}}"#,
            )
            .unwrap();
            let todo = {
                let mut state = scheduler.lock();
                let schedule = &mut state.diary.schedules[0];
                schedule.say = say;
                schedule.for_ = Address::Person("fixture-person".into());
                schedule.set_by = Address::Person("fixture-person".into());
                schedule.check = checking.then(|| "true".into());
                let occurrence = schedule.occurrence.as_mut().unwrap();
                occurrence.status = if checking {
                    Status::Checking
                } else {
                    Status::Due { number: 1 }
                };
                // What the look read while the person still named this seat their assistant.
                Todo {
                    id: schedule.id,
                    seat: schedule.seat.clone(),
                    for_: schedule.for_.clone(),
                    set_by: schedule.set_by.clone(),
                    text: schedule.text.clone(),
                    check: schedule.check.clone(),
                    check_result: None,
                    say,
                    occurrence: occurrence.clone(),
                    offered: None,
                }
            };
            let case = format!("say={say} checking={checking}");
            let d = Arc::new(Daemon::for_test(home.path(), scheduler));
            if checking {
                d.schedules().start_check(&d, todo);
                assert!(
                    d.schedules().lock().checking.is_empty(),
                    "{case}: no check started"
                );
            } else if say {
                d.schedules().store_text(&d, &todo);
            } else {
                assert!(d.schedules().store_firing(&d, &todo).unwrap().is_none());
            }
            assert_eq!(d.store().last_number(), 0, "{case}: nothing stored");
            let state = d.schedules().lock();
            let status = &state.diary.schedules[0].occurrence.as_ref().unwrap().status;
            assert!(
                matches!(status, Status::Failed { why, .. } if why.contains("is not @fixture-person's assistant")),
                "{case}: {status:?}"
            );
            assert!(
                state.diary.owed.iter().all(|o| o.skip_notice),
                "{case}: only the skip is owed"
            );
        }
    }

    #[test]
    fn a_stored_firing_still_due_is_recovered_after_revocation() {
        for (case, people) in [
            (
                "assistant_revoked",
                r#"{"fixture-person":{"reach":["assistant"]}}"#,
            ),
            (
                "reach_revoked",
                r#"{"fixture-person":{"reach":["other"],"assistant":"assistant"}}"#,
            ),
            ("person_removed", r#"{}"#),
        ] {
            let (home, scheduler, _) = scheduler(1);
            std::fs::write(home.path().join("people.json"), people).unwrap();
            {
                let mut state = scheduler.lock();
                let schedule = &mut state.diary.schedules[0];
                schedule.for_ = Address::Person("fixture-person".into());
                schedule.set_by = Address::Person("fixture-person".into());
                schedule.occurrence.as_mut().unwrap().status = Status::Due { number: 1 };
                // Avoid spawning a seat-start thread against a fixture without a seat.toml.
                state.starting.insert("assistant".into());
            }
            let d = Arc::new(Daemon::for_test(home.path(), scheduler));
            // Simulate a crash after Router::store_firing appended the message, before Waiting was saved.
            let stored = d
                .store()
                .append(atm_core::message::Draft {
                    from: Address::Person("fixture-person".into()),
                    to: Address::Agent("assistant".into()),
                    body: "check the oven".into(),
                    reply_to: None,
                    blocker: false,
                    fyi: false,
                    notice: false,
                    final_text: false,
                    firing: Some(Firing {
                        schedule: "s1".parse().unwrap(),
                        for_: Address::Person("fixture-person".into()),
                        due: 1_000,
                        attempt: 1,
                        check: None,
                    }),
                    sent_at: None,
                })
                .unwrap();

            d.schedules().look(&d);

            assert_eq!(
                d.store().last_number(),
                stored.number(),
                "{case}: recovered the stored firing without duplicating or skipping"
            );
            let want = Status::Waiting {
                attempt: Try {
                    number: 1,
                    message: stored.id,
                },
            };
            let state = d.schedules().lock();
            assert_eq!(
                state.diary.schedules[0].occurrence.as_ref().unwrap().status,
                want,
                "{case}"
            );
            assert!(state.diary.owed.is_empty(), "{case}: no skip notice owed");
            let saved = Diary::load(&home.path().join("schedules.json")).unwrap();
            assert_eq!(
                saved.schedules[0].occurrence.as_ref().unwrap().status,
                want,
                "{case}: Waiting status persisted on disk"
            );
        }
    }

    #[test]
    fn an_already_owed_say_is_paid_while_new_due_admissions_skip_after_revocation() {
        for (case, people, why_fragment) in [
            (
                "assistant_revoked",
                r#"{"fixture-person":{"reach":["assistant"]}}"#,
                "is not @fixture-person's assistant",
            ),
            (
                "reach_revoked",
                r#"{"fixture-person":{"reach":["other"],"assistant":"assistant"}}"#,
                "may not reach @fixture-person",
            ),
        ] {
            // 1. An already-owed --say message (saved atomically with Done) is still paid.
            {
                let home = tempfile::tempdir().unwrap();
                let path = home.path().join("schedules.json");
                std::fs::write(home.path().join("people.json"), people).unwrap();
                let s = Scheduler::open(path.clone(), GAP, GAP, GAP).unwrap();
                {
                    let mut state = s.lock();
                    state.diary.owed.push(Owed {
                        from: Address::Agent("assistant".into()),
                        to: Address::Person("fixture-person".into()),
                        reply_to: None,
                        body: "already admitted say".into(),
                        say: true,
                        skip_notice: false,
                    });
                    state.diary.save(&path).unwrap();
                }
                let d = Arc::new(Daemon::for_test(home.path(), s));
                d.schedules().look(&d);
                let messages = d.store().after(0);
                assert_eq!(messages.len(), 1, "{case}: owed --say message stored");
                assert_eq!(messages[0].body, "already admitted say", "{case}");
                assert!(messages[0].final_text && !messages[0].notice, "{case}");
                assert!(Diary::load(&path).unwrap().owed.is_empty(), "{case}");
            }

            // 2. A new firing (nothing stored yet), --say (not yet owed), or --check still skips.
            for (say, checking) in [(false, false), (true, false), (false, true)] {
                let (home, scheduler, _) = scheduler(1);
                std::fs::write(home.path().join("people.json"), people).unwrap();
                {
                    let mut state = scheduler.lock();
                    let schedule = &mut state.diary.schedules[0];
                    schedule.say = say;
                    schedule.for_ = Address::Person("fixture-person".into());
                    schedule.set_by = Address::Person("fixture-person".into());
                    schedule.check = checking.then(|| "true".into());
                    schedule.occurrence.as_mut().unwrap().status = if checking {
                        Status::Checking
                    } else {
                        Status::Due { number: 1 }
                    };
                }
                let label = format!("{case} say={say} checking={checking}");
                let d = Arc::new(Daemon::for_test(home.path(), scheduler));
                d.schedules().look(&d);
                let messages = d.store().after(0);
                assert!(
                    messages
                        .iter()
                        .all(|m| m.notice && m.firing.is_none() && !m.final_text),
                    "{label}: no firing or --say text admitted: {messages:?}"
                );
                let state = d.schedules().lock();
                assert!(state.checking.is_empty(), "{label}: no check started");
                let status = &state.diary.schedules[0].occurrence.as_ref().unwrap().status;
                assert!(
                    matches!(status, Status::Failed { why, .. } if why.contains(why_fragment)),
                    "{label}: {status:?}"
                );
            }
        }
    }

    #[test]
    fn a_skip_is_not_sent_to_a_setter_who_lost_reach() {
        let (home, scheduler, _) = scheduler(1);
        let due = now_ms().saturating_sub(1);
        std::fs::write(
            home.path().join("people.json"),
            r#"{
                "fixture-setter":{"reach":["other"]},
                "fixture-recipient":{"reach":["assistant","other"],"assistant":"other"}
            }"#,
        )
        .unwrap();
        let id = {
            let mut state = scheduler.lock();
            let schedule = &mut state.diary.schedules[0];
            schedule.say = true;
            schedule.for_ = Address::Person("fixture-recipient".into());
            schedule.set_by = Address::Person("fixture-setter".into());
            schedule.when = When::Once(due);
            schedule.next = Some(due);
            schedule.occurrence = None;
            schedule.id
        };
        let d = Arc::new(Daemon::for_test(home.path(), scheduler));
        d.schedules().look(&d);
        let state = d.schedules().lock();
        assert!(matches!(
            state
                .diary
                .get(id)
                .unwrap()
                .occurrence
                .as_ref()
                .unwrap()
                .status,
            Status::Failed { .. }
        ));
        assert!(
            state.diary.owed.is_empty(),
            "the refused notice is not kept for later"
        );
        assert_eq!(
            d.store().last_number(),
            0,
            "even the skip notice must respect reach"
        );
    }

    #[test]
    fn paying_an_old_diary_still_checks_reach_for_a_skip() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("schedules.json");
        std::fs::write(
            home.path().join("people.json"),
            r#"{
            "fixture-setter":{"reach":["other"]},
            "fixture-reachable":{"reach":["assistant"]}
        }"#,
        )
        .unwrap();
        // The preceding binary saved Skip notices without any discriminator beyond their shape and text.
        std::fs::write(&path, r#"{"next_id":4,"schedules":[],"owed":[
            {"from":"assistant","to":"@fixture-setter","body":"Skipped s1: policy changed"},
            {"from":"assistant","to":"@fixture-reachable","body":"Skipped s2: policy changed"},
            {"from":"assistant","to":"@fixture-setter","body":"Already-admitted turn notice"},
            {"from":"assistant","to":"@fixture-reachable","body":"Skipped s4: literal text","say":true}
        ]}"#).unwrap();
        let s = Scheduler::open(path.clone(), GAP, GAP, GAP).unwrap();
        let d = Arc::new(Daemon::for_test(home.path(), s));
        d.schedules().look(&d);
        let messages = d.store().after(0);
        assert_eq!(
            messages
                .iter()
                .map(|m| (m.body.as_str(), m.notice))
                .collect::<Vec<_>>(),
            [
                ("Skipped s2: policy changed", true),
                ("Already-admitted turn notice", true),
                ("Skipped s4: literal text", false),
            ]
        );
        assert!(Diary::load(&path).unwrap().owed.is_empty());
    }

    #[test]
    fn a_diary_save_error_defers_both_checks_and_plain_scheduled_text() {
        let (home, mut scheduler, _) = scheduler(1);
        let blocked = home.path().join("not-a-directory");
        std::fs::write(&blocked, "fixture").unwrap();
        scheduler.path = blocked.join("schedules.json");
        let due = now_ms().saturating_sub(1);
        let check = {
            let mut state = scheduler.lock();
            let plain = &mut state.diary.schedules[0];
            plain.say = true;
            plain.for_ = Address::Agent("reader".into());
            plain.when = When::Once(due);
            plain.next = Some(due);
            plain.occurrence = None;
            let checked = plain.clone();
            state
                .diary
                .add(|id| Schedule {
                    id,
                    say: false,
                    check: Some("true".into()),
                    ..checked
                })
                .unwrap()
        };
        let d = Arc::new(Daemon::for_test(home.path(), scheduler));
        d.schedules().look(&d);
        let state = d.schedules().lock();
        assert!(state.checking.is_empty());
        assert_eq!(
            state.diary.get(check).unwrap().open().unwrap().status,
            Status::Checking
        );
        assert_eq!(
            state
                .diary
                .get("s1".parse().unwrap())
                .unwrap()
                .open()
                .unwrap()
                .status,
            Status::Due { number: 1 }
        );
        assert!(state.diary.owed.is_empty());
        drop(state);
        assert_eq!(d.store().last_number(), 0);

        std::fs::remove_file(&blocked).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        d.schedules().look(&d);
        let message = d.store().get(&"m1".parse().unwrap()).unwrap();
        assert_eq!(message.body, "check the oven");
        assert!(message.final_text && message.firing.is_none());
    }

    #[test]
    fn a_pause_or_rm_waits_for_a_start_already_past_its_check() {
        for rm in [false, true] {
            let (home, s, _) = scheduler(1);
            let d = Daemon::for_test(home.path(), s);
            let person = person();
            // A start of the seat that asked whether its firing is still wanted, and is launching it.
            let start = d.claim("assistant").unwrap();
            let early = thread::scope(|scope| {
                let change = scope.spawn(|| {
                    if rm {
                        let id = "s1".into();
                        d.schedules()
                            .rm(&d, &person, ScheduleRmParams { id })
                            .map(drop)
                    } else {
                        let target = "s1".into();
                        let p = ScheduleTargetParams { target };
                        d.schedules().pause(&d, &person, p).map(drop)
                    }
                });
                thread::sleep(Duration::from_millis(200));
                let early = change.is_finished();
                drop(start);
                change.join().unwrap().unwrap();
                early
            });
            assert!(!early, "rm {rm}: returned while a start was launching");
        }
    }

    #[test]
    fn a_pause_or_rm_the_caller_may_not_make_claims_nothing() {
        let (home, s, _) = scheduler(1);
        let d = Daemon::for_test(home.path(), s);
        // A seat "other", running: it changes only its own schedules.
        let run = ProcId { pid: 1, start: 2 };
        let id: atm_core::id::AgentId = "other".parse().unwrap();
        let other = Caller::Agent(
            Box::new(atm_core::registry::Record {
                harness: "claude".into(),
                model: None,
                effort: None,
                dir: home.path().into(),
                args: vec![],
                wrapper: vec![],
                launcher: run,
                agent: run,
                input: d.config().paths.input(&id),
                output: d.config().paths.output(&id),
                manage: false,
                sandbox: Default::default(),
                unboxed: false,
                grants: Default::default(),
                seat: Some("other".parse().unwrap()),
                started_by: None,
                skills: Vec::new(),
                mcps: Vec::new(),
                id,
            }),
            None,
        );
        let person = person();
        let pause = |from: &Caller, target: &str| {
            let p = ScheduleTargetParams {
                target: target.into(),
            };
            d.schedules().pause(&d, from, p).map(drop)
        };
        let rm = |from: &Caller, id: &str| {
            let p = ScheduleRmParams { id: id.into() };
            d.schedules().rm(&d, from, p).map(drop)
        };
        // Each seat is being started: refused at once, never held up by (or holding) a seat it may not change.
        let _assistant = d.claim("assistant").unwrap();
        let _ghost = d.claim("ghost").unwrap();
        let started = std::time::Instant::now();
        assert_eq!(pause(&other, "s1").unwrap_err().code, code::REFUSED);
        assert_eq!(pause(&other, "assistant").unwrap_err().code, code::REFUSED);
        assert_eq!(rm(&other, "s1").unwrap_err().code, code::REFUSED);
        assert_eq!(pause(&person, "ghost").unwrap_err().code, code::NOT_FOUND);
        assert_eq!(rm(&person, "ghost").unwrap_err().code, code::NOT_FOUND);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn the_last_failed_try_is_saved_with_its_notice_owed() {
        let (home, s, message) = scheduler(3);
        let end = s.ended(&message, "", Some("boom"), None, Some(0.42));
        // The worker sends nothing: the notice is owed, and stored by the scheduler.
        assert!(matches!(end, FiringEnd::Nothing));
        // What a restart would find: the failure, and the notice still to store.
        let diary = Diary::load(&home.path().join("schedules.json")).unwrap();
        let schedule = diary.get("s1".parse().unwrap()).unwrap();
        let failed = Status::Failed {
            why: "boom".into(),
            late_ms: 100,
        };
        assert_eq!(schedule.occurrence.as_ref().unwrap().status, failed);
        assert_eq!(schedule.occurrence.as_ref().unwrap().cost, Some(0.42));
        assert_eq!(diary.owed.len(), 1);
        assert_eq!(diary.owed[0].reply_to, Some("m9".parse().unwrap()));
        assert_eq!(
            diary.owed[0].body,
            r#"s1 failed after 3 tries (boom); assistant did not do: "check the oven""#
        );
    }

    #[test]
    fn a_stopped_firing_is_saved_with_its_notice_owed() {
        let (home, s, _) = scheduler(1);
        s.gone("assistant", true, &[]);
        let diary = Diary::load(&home.path().join("schedules.json")).unwrap();
        assert_eq!(
            diary
                .get("s1".parse().unwrap())
                .unwrap()
                .occurrence
                .as_ref()
                .unwrap()
                .status,
            Status::Stopped { late_ms: 100 }
        );
        assert_eq!(diary.owed.len(), 1);
        assert_eq!(diary.owed[0].body, "assistant stopped before answering");
        assert_eq!(diary.owed[0].to, Address::Person("ada".into()));
    }
}
