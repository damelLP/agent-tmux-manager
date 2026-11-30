//! Journal-order task notice projection. Eligibility is for recovery only;
//! the writer can pay a lapsed slot when its live worker picks that identity.
use crate::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Predicate {
    Always,
    Answer(TaskState),
    Cancelled,
    OtherHolder,
    Withdrawal,
    Superseded,
}

impl Predicate {
    fn matches(self, state: &OrgState, owing: &TaskId, slot: &OwedNotice) -> Option<bool> {
        let task = state.task(owing)?;
        let reader = match &slot.to {
            Address::Agent(agent) => Some(agent),
            _ => None,
        };
        let prior = if slot.purpose == "lost" {
            reader
        } else {
            slot.prior.as_ref()
        };
        Some(match self {
            Self::Always => true,
            Self::Answer(answer) => task.state == answer && task.agent_id.as_ref() == reader,
            Self::Cancelled => task.state == TaskState::Cancelled,
            Self::OtherHolder => task.agent_id.as_ref() != Some(prior?),
            Self::Withdrawal => {
                task.state == TaskState::Working && task.agent_id.as_ref() == Some(prior?)
            }
            Self::Superseded => {
                let review = state.task(&slot.task)?;
                task.review_task.as_ref() != Some(&slot.task)
                    && review.kind == TaskKind::Review
                    && review.judges.as_ref() == Some(owing)
                    && matches!(
                        review.state,
                        TaskState::Assigned
                            | TaskState::Working
                            | TaskState::Waiting
                            | TaskState::Blocked
                            | TaskState::ChangesRequested
                    )
                    && review.agent_id.as_ref() == reader
            }
        })
    }
}

fn known(purpose: &str) -> bool {
    matches!(
        purpose,
        "brief" | "report" | "answer" | "lost" | "changed" | "review_superseded"
    )
}

/// Decode the portions of the recipe that this version knows how to prove.
fn recipe(event: &OrgEvent, owing: &TaskId, by: &Address, slot: &OwedNotice) -> Option<Predicate> {
    use MessageKind::{Answer, Brief, Note, Report};
    let agent = matches!(slot.to, Address::Agent(_));
    if (slot.purpose == "review_superseded") == (owing == &slot.task)
        || (by == &slot.to && (agent || slot.kind == Note))
        || (slot.state.is_some() && slot.purpose != "answer")
        || (slot.change.is_some() && !matches!(slot.purpose.as_str(), "lost" | "changed"))
        || (slot.prior.is_some() && slot.purpose != "changed")
        || slot.to == Address::System
    {
        return None;
    }
    let transition = match event {
        OrgEvent::TaskAssigned(_) => Some("assigned"),
        OrgEvent::TaskStateChanged(e) => match e.state {
            TaskState::Open => Some("open"),
            TaskState::Cancelled => Some("cancelled"),
            TaskState::Working => Some("submission_withdrawn"),
            _ => None,
        },
        _ => None,
    };
    match (slot.purpose.as_str(), slot.kind) {
        ("brief", Brief) if matches!(event, OrgEvent::TaskAssigned(e) if Address::Agent(e.agent_id.clone()) == slot.to) => {
            Some(Predicate::Always)
        }
        ("report", Report) if matches!(event, OrgEvent::TaskSubmitted(_)) => {
            Some(Predicate::Always)
        }
        ("answer", Answer) if agent => match (event, slot.state?) {
            (OrgEvent::TaskVerdict(e), TaskState::Working)
                if e.verdict == TaskVerdict::Accepted =>
            {
                Some(Predicate::Answer(TaskState::Working))
            }
            (OrgEvent::TaskVerdict(e), TaskState::ChangesRequested)
                if e.verdict == TaskVerdict::ChangesRequested =>
            {
                Some(Predicate::Answer(TaskState::ChangesRequested))
            }
            _ => None,
        },
        ("lost" | "changed", Note) if slot.change.as_deref() == transition => {
            match (slot.purpose.as_str(), transition?) {
                ("lost", "cancelled") if agent => Some(Predicate::Cancelled),
                ("changed", "cancelled") if slot.prior.is_none() => Some(Predicate::Cancelled),
                ("lost", "assigned" | "open") if agent => Some(Predicate::OtherHolder),
                ("changed", "assigned" | "open") if slot.prior.is_some() => {
                    Some(Predicate::OtherHolder)
                }
                ("changed", "submission_withdrawn") if slot.prior.is_some() => {
                    Some(Predicate::Withdrawal)
                }
                _ => None,
            }
        }
        ("review_superseded", Note)
            if agent && (matches!(event, OrgEvent::TaskVerdict(_)) || transition.is_some()) =>
        {
            Some(Predicate::Superseded)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StampedSlot {
    payload: OwedNotice,
    predicate: Option<Predicate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StampedFact {
    task: TaskId,
    by: Address,
    slots: Vec<StampedSlot>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NoticeIndex {
    stamped: BTreeMap<u64, StampedFact>,
    paid: BTreeMap<NoticeKey, MessageId>,
    owed: BTreeSet<NoticeKey>,
    by_task: BTreeMap<TaskId, BTreeSet<NoticeKey>>,
    watched: BTreeMap<TaskId, BTreeSet<NoticeKey>>,
}

impl NoticeIndex {
    fn lookup(&self, key: NoticeKey) -> Option<(&StampedFact, &StampedSlot)> {
        let fact = self.stamped.get(&key.fact)?;
        Some((fact, fact.slots.get(usize::try_from(key.slot).ok()?)?))
    }

    fn stop_owing(&mut self, key: NoticeKey) {
        if !self.owed.remove(&key) {
            return;
        }
        let Some((fact, slot)) = self.lookup(key) else {
            return;
        };
        let (task, linked) = (fact.task.clone(), slot.payload.task.clone());
        for id in [&task]
            .into_iter()
            .chain((task != linked).then_some(&linked))
        {
            for index in [&mut self.by_task, &mut self.watched] {
                if let Some(keys) = index.get_mut(id) {
                    keys.remove(&key);
                    if keys.is_empty() {
                        index.remove(id);
                    }
                }
            }
        }
    }
}

impl OrgState {
    /// The frozen payload, regardless of whether it is owed, lapsed or paid.
    #[must_use]
    pub fn notice_slot(&self, key: NoticeKey) -> Option<&OwedNotice> {
        self.notices.lookup(key).map(|(_, slot)| &slot.payload)
    }

    /// The first payment, with its original content (not the edit/remove overlay).
    #[must_use]
    pub fn notice_post(&self, key: NoticeKey) -> Option<&Post> {
        self.notices
            .paid
            .get(&key)
            .and_then(|id| self.channel.posts.get(id))
    }

    /// Owed entries in journal order, optionally scoped to either the owing or
    /// linked task. Each tuple is (key, owing task, author, payload, trusted).
    /// Unknown purposes remain owed, but cannot be attempted by this version.
    pub fn owed_notices<'a>(
        &'a self,
        task: Option<&TaskId>,
        after: Option<NoticeKey>,
    ) -> impl Iterator<Item = (NoticeKey, &'a TaskId, &'a Address, &'a OwedNotice, bool)> + 'a {
        let keys = match task {
            Some(task) => self.notices.by_task.get(task),
            None => Some(&self.notices.owed),
        };
        let lower = after.map_or(Unbounded, Excluded);
        keys.into_iter()
            .flat_map(move |keys| keys.range((lower, Unbounded)))
            .filter_map(|&key| {
                let (fact, slot) = self.notices.lookup(key)?;
                Some((
                    key,
                    &fact.task,
                    &fact.by,
                    &slot.payload,
                    slot.predicate.is_some() || !known(&slot.payload.purpose),
                ))
            })
    }

    pub(crate) fn require_notice(&self, key: NoticeKey) -> Result<(), ApplyError> {
        self.notices
            .lookup(key)
            .map(|_| ())
            .ok_or(ApplyError::UnknownNoticeSlot(key))
    }

    pub(crate) fn notice_identity(
        &self,
        key: NoticeKey,
    ) -> Result<(&Address, &OwedNotice), Refusal> {
        let (fact, slot) = self
            .notices
            .lookup(key)
            .ok_or(ApplyError::UnknownNoticeSlot(key))?;
        if !known(&slot.payload.purpose) {
            return Err(ChannelRefusal::UnknownNoticePurpose.into());
        }
        Ok((&fact.by, &slot.payload))
    }

    fn recheck_notices(&mut self, id: &TaskId) {
        let lapsed: Vec<_> = self
            .notices
            .watched
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|&key| {
                let (fact, slot) = self.notices.lookup(key)?;
                match slot.predicate?.matches(self, &fact.task, &slot.payload) {
                    Some(true) => None,
                    eligible => Some((key, eligible)),
                }
            })
            .collect();
        for (key, eligible) in lapsed {
            if eligible == Some(false) {
                self.notices.stop_owing(key);
            } else if let Some(slot) = self
                .notices
                .stamped
                .get_mut(&key.fact)
                .and_then(|f| f.slots.get_mut(usize::try_from(key.slot).ok()?))
            {
                // Inability to prove the predicate is not proof of a lapse.
                slot.predicate = None;
            }
        }
    }

    pub(crate) fn apply_notices(&mut self, seq: u64, event: &OrgEvent) {
        let (task, by, owes) = match event {
            OrgEvent::TaskAssigned(e) => (&e.task_id, &e.by, &e.owes),
            OrgEvent::TaskSubmitted(e) => (&e.task_id, &e.by, &e.owes),
            OrgEvent::TaskStateChanged(e) => (&e.task_id, &e.by, &e.owes),
            OrgEvent::TaskVerdict(e) => (&e.task_id, &e.by, &e.owes),
            OrgEvent::TaskReviewStarted(e) => return self.recheck_notices(&e.task_id),
            OrgEvent::DecisionOverruled(e) => {
                for task in e.redo_tasks.iter().flatten() {
                    self.recheck_notices(task);
                }
                return;
            }
            OrgEvent::ChannelPosted(e) => {
                if let Some(key) = e.notice {
                    self.notices.paid.entry(key).or_insert(MessageId::new(seq));
                    self.notices.stop_owing(key);
                }
                return;
            }
            _ => return,
        };
        // Check older debt first. This fact's slots start at this prefix.
        self.recheck_notices(task);
        if owes.is_empty() {
            return;
        }
        let mut readers = BTreeSet::new();
        let mut stamped = Vec::with_capacity(owes.len());
        for (ordinal, payload) in owes.iter().enumerate() {
            let Ok(slot) = u64::try_from(ordinal) else {
                break;
            };
            let key = NoticeKey { fact: seq, slot };
            let predicate = recipe(event, task, by, payload).filter(|p| {
                p.matches(self, task, payload) == Some(true)
                    && readers.insert((&payload.to, &payload.task))
            });
            stamped.push(StampedSlot {
                payload: payload.clone(),
                predicate,
            });
            self.notices.owed.insert(key);
            for id in [task]
                .into_iter()
                .chain((task != &payload.task).then_some(&payload.task))
            {
                self.notices
                    .by_task
                    .entry(id.clone())
                    .or_default()
                    .insert(key);
                if predicate.is_some_and(|p| p != Predicate::Always) {
                    self.notices
                        .watched
                        .entry(id.clone())
                        .or_default()
                        .insert(key);
                }
            }
        }
        self.notices.stamped.insert(
            seq,
            StampedFact {
                task: task.clone(),
                by: by.clone(),
                slots: stamped,
            },
        );
    }
}
