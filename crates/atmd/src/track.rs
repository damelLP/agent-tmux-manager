//! The tracker: what to write to an agent's pipe and what each final text answers. Pure: no I/O, no clock.

use atm_core::address::{Address, AddressKind};
use atm_core::harness::{Event, ABORTED};
use atm_core::id::MessageId;
use atm_core::message::Message;
use atm_core::render::How;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A line the harness refuses this many times is dropped.
const REFUSALS: u32 = 3;

/// What the tracker may ask about the store.
pub trait Facts {
    fn message(&self, id: &MessageId) -> Option<Message>;
    fn answered(&self, id: &MessageId) -> bool;
    fn is_command(&self, message: &Message) -> bool;
    /// Firing `message` is still to be given to the agent: its schedule has not ended it, moved it on, removed
    /// it or paused it meanwhile.
    fn wanted(&self, _message: &Message) -> bool {
        true
    }
}

/// What the agent's thread should do next.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Write {
        marker: String,
        id: MessageId,
        how: How,
        intro: bool,
    },
    Answer {
        to: MessageId,
        also_answers: Vec<MessageId>,
        text: String,
        error: Option<String>,
        /// The turn was interrupted, by this caller.
        by: Option<Address>,
    },
    Drop {
        id: MessageId,
        why: String,
    },
}

/// A message not yet written to the agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Waiting {
    id: MessageId,
    /// A slipped-in blocker whose turn ended without an answer: it gets a turn of its own, ahead of the rest.
    again: bool,
    /// The original queue position after an edit gives this entry a new ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<MessageId>,
    /// Known not to have left atmd. Older checkpoints don't prove that for waiting entries.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    editable: bool,
}

impl Waiting {
    fn new(id: MessageId, again: bool, editable: bool) -> Self {
        Self {
            id,
            again,
            order: None,
            editable,
        }
    }

    fn order(&self) -> MessageId {
        self.order.unwrap_or(self.id)
    }
}

/// A line written to the agent that the harness has not yet taken into the conversation.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Written {
    marker: String,
    id: MessageId,
    /// Save additions as slips with an optional anchor, so an older daemon can still resume them as slips.
    how: How,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addition_to: Option<MessageId>,
    intro: bool,
    /// Context in this frame that is only taken when the harness takes the starter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fyis: Vec<Waiting>,
    /// The harness has said it has the line, so a restart need not write it again.
    received: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<MessageId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    editable: bool,
}

/// A running turn: the message that started it (none for one the harness began itself) and the messages slipped
/// into it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Turn {
    starter: Option<MessageId>,
    slipped: Vec<MessageId>,
    /// The slips shown as additions to this starter, not to an earlier turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additions: Vec<MessageId>,
}

impl Turn {
    fn new(starter: Option<MessageId>) -> Self {
        Self {
            starter,
            slipped: Vec::new(),
            additions: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(from = "TurnFields", into = "TurnFields")]
enum TurnState {
    Idle { since: Option<u64> },
    Open(Turn),
}

// Preserve the original flat checkpoint fields. An open turn supersedes an obsolete idle timestamp.
#[derive(Serialize, Deserialize)]
struct TurnFields {
    turn: Option<Turn>,
    idle_since: Option<u64>,
}

impl From<TurnFields> for TurnState {
    fn from(fields: TurnFields) -> Self {
        match fields.turn {
            Some(turn) => Self::Open(turn),
            None => Self::Idle {
                since: fields.idle_since,
            },
        }
    }
}

impl From<TurnState> for TurnFields {
    fn from(state: TurnState) -> Self {
        let (turn, idle_since) = match state {
            TurnState::Open(turn) => (Some(turn), None),
            TurnState::Idle { since } => (None, since),
        };
        Self { turn, idle_since }
    }
}

impl TurnState {
    fn current(&self) -> Option<&Turn> {
        match self {
            Self::Open(turn) => Some(turn),
            Self::Idle { .. } => None,
        }
    }

    fn end(&mut self) -> Option<Turn> {
        match std::mem::replace(self, Self::Idle { since: None }) {
            Self::Open(turn) => Some(turn),
            idle => {
                *self = idle;
                None
            }
        }
    }
}

/// After a person's interrupt: nothing waiting is written until `by` writes or `until` passes (goal 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub by: Address,
    /// Milliseconds since the Unix epoch.
    pub until: u64,
    /// The mark when the hold began: only a message from `by` numbered above it ends the hold, not one they sent
    /// before interrupting and that waits again.
    after: u64,
    /// What the harness would not drop at the interrupt: it runs next, so the hold does not cover it.
    #[serde(default)]
    pub kept: Vec<MessageId>,
}

/// Where the interrupt's own line is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    /// Written, or to be, under this marker; the harness has not answered it.
    Sent(String),
    /// The harness said it is ending the turn it runs: the end has yet to come.
    Answered,
}

/// Both a sent request and an accepted request waiting for turn end have a deadline.
/// A lost request still owns an abort of its target, but permits sending a fresh control.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(from = "InterruptFields", into = "InterruptFields")]
enum InterruptState {
    #[default]
    None,
    Pending {
        target: InterruptTarget,
        control: Control,
        expires: u64,
    },
    Lost {
        target: InterruptTarget,
    },
}

#[derive(Clone, Debug)]
struct InterruptTarget {
    by: Address,
    starter: Option<MessageId>,
    /// True if `self.hold` was newly created for this interrupt (rather than pre-existing from an
    /// earlier interrupt), so a refusal clears it even when a person joined a manager's interrupt.
    hold_installed: bool,
}

impl InterruptState {
    fn target(&self) -> Option<&InterruptTarget> {
        match self {
            Self::Pending { target, .. } | Self::Lost { target } => Some(target),
            Self::None => None,
        }
    }

    fn target_mut(&mut self) -> Option<&mut InterruptTarget> {
        match self {
            Self::Pending { target, .. } | Self::Lost { target } => Some(target),
            Self::None => None,
        }
    }
}

// Older checkpoints with a control but no deadline must let go at once on restart.
#[derive(Default, Serialize, Deserialize)]
struct InterruptFields {
    interrupting: Option<Address>,
    control: Option<Control>,
    expires: Option<u64>,
    interrupted: Option<MessageId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hold_installed: bool,
}

impl From<InterruptFields> for InterruptState {
    fn from(fields: InterruptFields) -> Self {
        let Some(by) = fields.interrupting else {
            return Self::None;
        };
        let target = InterruptTarget {
            by,
            starter: fields.interrupted,
            hold_installed: fields.hold_installed,
        };
        match fields.control {
            Some(control) => Self::Pending {
                target,
                control,
                expires: fields.expires.unwrap_or(0),
            },
            None => Self::Lost { target },
        }
    }
}

impl From<InterruptState> for InterruptFields {
    fn from(state: InterruptState) -> Self {
        let (target, control, expires) = match state {
            InterruptState::None => return Self::default(),
            InterruptState::Pending {
                target,
                control,
                expires,
            } => (target, Some(control), Some(expires)),
            InterruptState::Lost { target } => (target, None, None),
        };
        Self {
            interrupting: Some(target.by),
            interrupted: target.starter,
            control,
            expires,
            hold_installed: target.hold_installed,
        }
    }
}

/// How long after its turn ended a slip may stay written, neither taken nor given back, before it waits again: the
/// most a harness's lost answer to an interrupt (which gives back what it drops) holds up delivery.
pub const UNTAKEN_MS: u64 = 10_000;

/// One agent's delivery state. All of it is saved, so atmd carries on from it after a restart.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tracker {
    waiting: Vec<Waiting>,
    /// Deliver the failed starter as an ordinary start, before even an urgent slip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_first: Option<MessageId>,
    written: Vec<Written>,
    #[serde(flatten)]
    turn: TurnState,
    quiet_until: Option<u64>,
    /// The agent has been shown how to message: a line that carried the intro was taken.
    introduced: bool,
    /// Counts writes, so every write has a marker of its own.
    seq: u64,
    /// The highest message number seen.
    mark: u64,
    /// How many times in a row the harness has refused a write of each id.
    refused: BTreeMap<MessageId, u32>,
    #[serde(flatten)]
    interrupt: InterruptState,
    #[serde(default)]
    hold: Option<Hold>,
}

impl Tracker {
    /// A new agent's tracker. Messages numbered `mark` or below are not for it.
    pub fn fresh(mark: u64) -> Tracker {
        Tracker {
            waiting: Vec::new(),
            retry_first: None,
            written: Vec::new(),
            turn: TurnState::Idle { since: None },
            quiet_until: None,
            introduced: false,
            seq: 0,
            mark,
            refused: BTreeMap::new(),
            interrupt: InterruptState::None,
            hold: None,
        }
    }

    pub fn mark(&self) -> u64 {
        self.mark
    }

    /// A message for this agent. One at or below the mark has been offered before and is ignored. A firing is
    /// never taken this way: only the scheduler hands one on, with [`Tracker::offer_firing`]. Self-schedule
    /// results are never taken, including when replaying the log on restart.
    pub fn offer(&mut self, message: &Message) {
        if message.number() <= self.mark {
            return;
        }
        self.mark = message.number();
        if message.firing.is_some() || message.history_only() {
            return;
        }
        if let Some(old) = message.edits {
            self.replace_waiting(old, message.id);
        } else {
            self.waiting.push(Waiting::new(message.id, false, true));
        }
    }

    /// A firing for this agent, from the scheduler. It may have been stored before this run began (a firing
    /// belongs to its schedule, not to one run), so the mark does not apply. One this tracker already holds is
    /// ignored: the scheduler hands each firing on again after a restart.
    pub fn offer_firing(&mut self, message: &Message) {
        let id = &message.id;
        let held = self.waiting.iter().any(|entry| &entry.id == id)
            || self.written.iter().any(|entry| &entry.id == id)
            || self
                .turn
                .current()
                .is_some_and(|turn| turn.starter.as_ref() == Some(id) || turn.slipped.contains(id));
        if !held {
            self.waiting.push(Waiting::new(*id, false, false));
        }
    }

    /// Message `number` was handed to a waiting command instead: never write it.
    pub fn skip(&mut self, number: u64) {
        self.mark = self.mark.max(number);
    }

    /// A message that was skipped for a waiting command which then could not take it: it waits like any
    /// other, though the mark is at or past it.
    pub fn restore(&mut self, message: &Message) {
        self.mark = self.mark.max(message.number());
        self.waiting.push(Waiting::new(message.id, false, false));
    }

    /// Ask for quiet until `until`, or end it. An agent with no turn open is never quiet.
    pub fn quiet(&mut self, until: Option<u64>) {
        self.quiet_until = if self.open() { until } else { None };
    }

    /// `by` is ending the open turn. With `hold_until` (a person's interrupt), what waits is held for them. `line`:
    /// the marker of the interrupt line written for it, when one is (see [`Tracker::control`]), and when it stops
    /// being waited for.
    pub fn interrupt(&mut self, by: Address, hold_until: Option<u64>, line: Option<(String, u64)>) {
        // The first hold survives additional requests, including its original cutoff and any kept slips.
        let mut installed_hold = false;
        if let Some(until) = hold_until {
            if self.hold.is_none() {
                self.hold = Some(Hold {
                    by: by.clone(),
                    until,
                    after: self.mark,
                    kept: Vec::new(),
                });
                installed_hold = true;
            }
        }
        let starter = self.active_or_pending_starter().copied();
        if let Some((marker, expires)) = line {
            let prev_hold = self
                .interrupt
                .target()
                .is_some_and(|target| target.hold_installed);
            let by = self.interrupting().cloned().unwrap_or(by);
            self.interrupt = InterruptState::Pending {
                target: InterruptTarget {
                    by,
                    starter,
                    hold_installed: prev_hold || installed_hold,
                },
                control: Control::Sent(marker),
                expires,
            };
        } else if let Some(target) = self.interrupt.target_mut() {
            target.hold_installed |= installed_hold;
        } else {
            self.interrupt = InterruptState::Lost {
                target: InterruptTarget {
                    by,
                    starter,
                    hold_installed: installed_hold,
                },
            };
        }
    }

    /// A line given back by the harness or presumed dropped waits again, but may have left atmd.
    pub fn withdraw(&mut self, marker: &str) {
        self.requeue(marker, false);
    }

    /// A line known to have no bytes in the pipe can be queued again without losing editability.
    pub(crate) fn withdraw_unsent(&mut self, marker: &str) {
        self.requeue(marker, true);
    }

    fn requeue(&mut self, marker: &str, unsent: bool) {
        let Some(entry) = self.unwrite(marker) else {
            return;
        };
        self.restore_fyis(entry.fyis, unsent);
        self.reinsert(Waiting {
            id: entry.id,
            again: entry.how == How::Again,
            order: entry.order,
            editable: unsent && entry.editable,
        });
    }

    fn reinsert(&mut self, entry: Waiting) {
        let place = self
            .waiting
            .iter()
            .position(|waiting| waiting.order() > entry.order())
            .unwrap_or(self.waiting.len());
        self.waiting.insert(place, entry);
    }

    fn restore_fyis(&mut self, fyis: Vec<Waiting>, unsent: bool) {
        for mut fyi in fyis {
            fyi.editable &= unsent;
            self.reinsert(fyi);
        }
    }

    pub(crate) fn fyis(&self, marker: &str) -> impl Iterator<Item = MessageId> + '_ {
        self.written
            .iter()
            .find(|w| w.marker == marker)
            .into_iter()
            .flat_map(|w| w.fyis.iter().map(|fyi| fyi.id))
    }

    /// Put back the FYIs of a frame that is still wholly inside atmd.
    pub(crate) fn return_unsent_fyis(&mut self, marker: &str) {
        if let Some(w) = self.written.iter_mut().find(|w| w.marker == marker) {
            let fyis = std::mem::take(&mut w.fyis);
            self.restore_fyis(fyis, true);
        }
    }

    /// An editable wait has no marker; a formatted line still needs the pipe's proof it is unsent.
    pub(crate) fn edit_place(&self, id: MessageId) -> Option<Option<&str>> {
        if self
            .waiting
            .iter()
            .any(|w| w.id == id && w.editable && !w.again)
        {
            return Some(None);
        }
        self.written
            .iter()
            .find(|w| {
                !w.received
                    && (w.id == id && w.editable && w.how != How::Again
                        || w.fyis.iter().any(|fyi| fyi.id == id && fyi.editable))
            })
            .map(|w| Some(w.marker.as_str()))
    }

    pub(crate) fn marker_for(&self, id: MessageId) -> Option<&str> {
        self.written
            .iter()
            .find(|w| w.id == id || w.fyis.iter().any(|fyi| fyi.id == id))
            .map(|w| w.marker.as_str())
    }

    /// Replay can't prove an ordinary whole write didn't happen just before the last crash.
    pub(crate) fn disable_written_edits(&mut self) {
        for written in &mut self.written {
            written.editable = false;
            for fyi in &mut written.fyis {
                fyi.editable = false;
            }
        }
    }

    /// Change the ID in its existing slot, without moving the replay/offer high-water mark.
    pub(crate) fn replace_waiting(&mut self, old: MessageId, new: MessageId) {
        if let Some(entry) = self.waiting.iter_mut().find(|w| w.id == old) {
            entry.order = Some(entry.order());
            entry.id = new;
        }
    }

    /// The messages the harness has not taken in: written to it and not yet taken, or waiting. Not a slip that
    /// waits again after its turn ended unanswered, nor its writing again: the agent took that one in.
    pub fn untaken(&self) -> Vec<MessageId> {
        let written = self.written.iter().flat_map(|entry| {
            entry
                .fyis
                .iter()
                .map(|fyi| fyi.id)
                .chain((entry.how != How::Again).then_some(entry.id))
        });
        let waiting = self
            .waiting
            .iter()
            .filter(|entry| !entry.again)
            .map(|entry| entry.id);
        written.chain(waiting).collect()
    }

    /// Primary messages not yet taken, excluding re-delivery and piggybacked FYIs.
    pub(crate) fn untaken_wakes(&self) -> impl Iterator<Item = MessageId> + '_ {
        self.written
            .iter()
            .filter(|entry| entry.how != How::Again)
            .map(|entry| entry.id)
            .chain(
                self.waiting
                    .iter()
                    .filter(|entry| !entry.again)
                    .map(|entry| entry.id),
            )
    }

    /// No turn is open and no line is on its way in to start one.
    pub fn idle(&self) -> bool {
        !self.open() && self.written.is_empty()
    }

    /// The message that started the open turn.
    pub fn starter(&self) -> Option<&MessageId> {
        self.turn.current().and_then(|turn| turn.starter.as_ref())
    }

    /// The message owning this turn or, before its acknowledgement, on its way to start one.
    pub fn active_or_pending_starter(&self) -> Option<&MessageId> {
        self.starter().or_else(|| {
            self.written
                .iter()
                .find(|entry| !entry.how.is_slip())
                .map(|entry| &entry.id)
        })
    }

    /// A turn is open, whether a message started it or the harness did.
    pub fn open(&self) -> bool {
        matches!(self.turn, TurnState::Open(_))
    }

    /// The harness began a turn itself (claude does, when a background task it ran ends): delivery treats it as any
    /// open turn, and what it takes in meanwhile joins it.
    pub fn begin_own(&mut self) {
        if !self.open() {
            self.turn = TurnState::Open(Turn::new(None));
        }
    }

    /// A new marker that names no message, for a line that is not one: the interrupt.
    pub fn marker(&mut self) -> String {
        self.seq += 1;
        format!("{:08x}-0000-4000-8000-{:012x}", self.seq, 0)
    }

    /// Who is ending the open turn, while it ends.
    pub fn interrupting(&self) -> Option<&Address> {
        self.interrupt.target().map(|target| &target.by)
    }

    /// The interrupt's line, while one is out. An interrupt with none writes one; with one, it waits on that.
    pub fn control(&self) -> Option<&Control> {
        match &self.interrupt {
            InterruptState::Pending { control, .. } => Some(control),
            _ => None,
        }
    }

    /// The harness answered the interrupt line `marker`: it refused (`refused`), or it is ending what it runs, if
    /// anything is `running` (a turn of its own beginning included). False: the answer is not for the line out.
    pub fn answered(&mut self, marker: &str, refused: bool, running: bool) -> bool {
        let InterruptState::Pending {
            target, control, ..
        } = &mut self.interrupt
        else {
            return false;
        };
        if !matches!(control, Control::Sent(sent) if sent == marker) {
            return false;
        }
        if refused
            && (target.hold_installed
                || self.hold.as_ref().is_some_and(|hold| hold.by == target.by))
        {
            self.hold = None;
        }
        if running && !refused {
            *control = Control::Answered;
        } else {
            self.interrupt = InterruptState::None;
        }
        true
    }

    /// A restart dropped the interrupt line `marker`, which may not have gone out: nothing may answer it, so the
    /// next interrupt writes another. With no turn open there is nothing left to end.
    pub fn lost(&mut self, marker: &str) {
        if matches!(self.control(), Some(Control::Sent(sent)) if sent == marker) {
            self.lose_control();
        }
    }

    /// Discard the sent control. Only an open turn can still end on its caller's behalf.
    fn lose_control(&mut self) -> Option<String> {
        let InterruptState::Pending {
            target,
            control: Control::Sent(marker),
            ..
        } = std::mem::take(&mut self.interrupt)
        else {
            return None;
        };
        if self.open() {
            self.interrupt = InterruptState::Lost { target };
        }
        Some(marker)
    }

    /// An interrupt line still unanswered when its request gave up (`now` is past it) is let go as one lost at a
    /// restart: delivery goes on, and the next interrupt writes another.
    /// A yes with no turn's end by then is no longer waited on either: the turn goes on, as any other, and takes
    /// slips again. Returns the line let go, which is not to be written if it has not been.
    pub fn give_up(&mut self, now: u64) -> Option<String> {
        match &self.interrupt {
            InterruptState::Pending { expires, .. } if now >= *expires => self.lose_control(),
            _ => None,
        }
    }

    /// Whether the line `marker` is written and not yet taken or given back: else, if not yet sent, it is not
    /// to be.
    pub fn is_written(&self, marker: &str) -> bool {
        self.written_message(marker).is_some()
    }

    /// The message for a pending write, until the harness takes or returns the line.
    pub fn written_message(&self, marker: &str) -> Option<MessageId> {
        self.written
            .iter()
            .find(|entry| entry.marker == marker)
            .map(|entry| entry.id)
    }

    /// The hold after a person's interrupt, while it lasts.
    pub fn hold(&self) -> Option<&Hold> {
        self.hold.as_ref()
    }

    /// One event from the agent's output.
    pub fn event(&mut self, event: Event, facts: &dyn Facts) -> Vec<Action> {
        match event {
            Event::Received { marker } => {
                if let Some(entry) = self.written.iter_mut().find(|e| e.marker == marker) {
                    entry.received = true;
                }
                Vec::new()
            }
            Event::Taken { marker } => {
                if let Some(entry) = self.unwrite(&marker) {
                    self.refused.remove(&entry.id);
                    if self.retry_first == Some(entry.id) {
                        self.retry_first = None;
                    }
                    // Only now has the agent seen the intro: a refused line carries it again on its retry.
                    self.introduced |= entry.intro;
                    match &mut self.turn {
                        // A step can arrive before the receipt that identifies this turn's starter.
                        TurnState::Open(turn) if turn.starter.is_none() && !entry.how.is_slip() => {
                            turn.starter = Some(entry.id);
                        }
                        TurnState::Open(turn) => {
                            turn.slipped.push(entry.id);
                            if entry.addition_to.is_some() && entry.addition_to == turn.starter {
                                turn.additions.push(entry.id);
                            }
                        }
                        // Also a slip the harness took only after its turn ended: it started the next one.
                        TurnState::Idle { .. } => {
                            self.turn = TurnState::Open(Turn::new(Some(entry.id)));
                        }
                    }
                }
                Vec::new()
            }
            Event::UsageLimit { .. } => self.event(
                Event::Answered {
                    text: String::new(),
                    error: Some(atm_core::harness::USAGE_LIMIT.into()),
                },
                facts,
            ),
            Event::Answered { text, error } => {
                // A turn that ends well finished before the interrupt reached it: its sender gets its answer, and
                // the late interrupt ends what the harness runs by then, if anything.
                // Captured: claude 2.1.336, 2026-12-03: an interrupted turn's result is error_during_execution.
                // Captured: pi 1.6.1, 2026-12-03: an interrupted turn's stopReason is aborted.
                // Both answer an idle interrupt with success and do nothing else.
                // Only an abort is the interrupt's doing; a turn that ended otherwise ended on its own. Either way
                // the hold stays: the interrupter still speaks next.
                let aborted = error.as_deref() == Some(ABORTED);
                let by = self.interrupting().cloned().filter(|_| aborted);
                let turn = self.turn.end();
                // What the harness kept from the hold has run once its turn ends: it no longer runs first.
                if let (Some(hold), Some(turn)) = (&mut self.hold, &turn) {
                    hold.kept.retain(|id| {
                        turn.starter.as_ref() != Some(id) && !turn.slipped.contains(id)
                    });
                }
                let first = turn.as_ref().map(|turn| turn.starter)
                    == self.interrupt.target().map(|target| target.starter);
                // Unanswered, the interrupt still ends whatever runs when the harness reads it.
                if !matches!(self.control(), Some(Control::Sent(_))) {
                    self.interrupt = InterruptState::None;
                }
                // No turn open: one the harness began before atmd kept such turns (a state saved by an older atmd).
                let Some(turn) = turn else {
                    return Vec::new();
                };
                self.quiet_until = None;
                if by.is_some() && !first {
                    // The harness began this turn (a slip it held) before it read the interrupt, which ended this
                    // one instead: its messages wait again, under the hold. The agent has seen them.
                    let back = turn
                        .starter
                        .into_iter()
                        .chain(turn.slipped)
                        .filter(|id| unanswered(id, facts))
                        .map(|id| Waiting::new(id, true, false));
                    self.waiting.splice(0..0, back);
                    return Vec::new();
                }
                // Only a blocker is asked again: a message urgent only because it answers one was seen, and
                // nobody waits on it. After an interrupt every unanswered slip is: the turn was cut short.
                // Keep additions here as a fallback. `due` skips them once the grouped answer is stored.
                let again = turn
                    .slipped
                    .into_iter()
                    .filter(|id| {
                        unanswered(id, facts)
                            && (by.is_some() || facts.message(id).is_some_and(|m| m.blocker))
                    })
                    .map(|id| Waiting::new(id, true, false));
                self.waiting.splice(0..0, again);
                // A turn the harness began itself answers nobody. A firing's end always settles the firing.
                // A person still gets successful final text after an explicit mid-turn reply, but an empty
                // final doesn't send a no-answer notice when the starter was already answered.
                let has_final = by.is_none() && error.is_none() && !text.trim().is_empty();
                let ends = |id: &MessageId| {
                    facts.message(id).is_some_and(|m| {
                        m.firing.is_some()
                            || (m.wants_answer()
                                && ((has_final && m.from.kind() == AddressKind::Person)
                                    || !facts.answered(id)))
                    })
                };
                let mut also_answers = if has_final {
                    turn.additions
                } else {
                    Vec::new()
                };
                let to = turn.starter.filter(ends).or_else(|| {
                    // An agent that already got a reply to the starter should not get another reply to it.
                    // The final text still answers any additions, so anchor it on the first one still owed.
                    let first = also_answers.iter().position(|id| unanswered(id, facts))?;
                    Some(also_answers.remove(first))
                });
                let Some(to) = to else { return Vec::new() };
                vec![Action::Answer {
                    to,
                    also_answers,
                    text,
                    error,
                    by,
                }]
            }
            Event::Withdrawn { marker } => {
                self.withdraw(&marker);
                Vec::new()
            }
            Event::Kept { marker } => {
                let id = self.written.iter().find(|e| e.marker == marker);
                if let (Some(hold), Some(entry)) = (&mut self.hold, id) {
                    if !hold.kept.contains(&entry.id) {
                        hold.kept.push(entry.id);
                    }
                }
                Vec::new()
            }
            // The worker passes it on, with what the tracker cannot see: see `answered`.
            Event::Interrupt { .. } => Vec::new(),
            // Steps and context are status and trace, not delivery.
            Event::Step(_) | Event::Context { .. } | Event::TurnUsage(_) => Vec::new(),
            // The worker records it.
            Event::Setting(_) => Vec::new(),
            // The harness forgot the conversation: the next message carries the intro again.
            Event::Reset => {
                self.introduced = false;
                Vec::new()
            }
            Event::Refused { marker, why } => {
                let Some(entry) = self.unwrite(&marker) else {
                    return Vec::new();
                };
                self.restore_fyis(entry.fyis, false);
                let count = self.refused.entry(entry.id).or_insert(0);
                *count += 1;
                if *count < REFUSALS {
                    self.waiting.insert(
                        0,
                        Waiting {
                            id: entry.id,
                            again: entry.how == How::Again,
                            order: entry.order,
                            editable: false,
                        },
                    );
                    return Vec::new();
                }
                self.refused.remove(&entry.id);
                match facts.message(&entry.id) {
                    Some(_) => vec![Action::Drop { id: entry.id, why }],
                    None => Vec::new(),
                }
            }
        }
    }

    /// What to write now. `now` is milliseconds since the Unix epoch.
    pub fn due(&mut self, now: u64, timeout_ms: u64, facts: &dyn Facts) -> Vec<Action> {
        if self.quiet_until.is_some_and(|until| until <= now) {
            self.quiet_until = None;
        }
        if self.hold.as_ref().is_some_and(|hold| hold.until <= now) {
            self.hold = None;
        }
        // Until the harness answers the interrupt, nothing is written: a turn begun meanwhile would be the one the
        // interrupt ends.
        self.give_up(now);
        if matches!(self.control(), Some(Control::Sent(_))) {
            return Vec::new();
        }
        let open = self.open();
        let idle = match &mut self.turn {
            TurnState::Open(_) => 0,
            TurnState::Idle { since } => now.saturating_sub(*since.get_or_insert(now)),
        };
        // Slips written into a turn that has ended, and that the harness has neither taken nor given back since:
        // it dropped them without saying so (its answer lost, or late). They wait again, in their places.
        if idle >= UNTAKEN_MS && self.written.iter().all(|entry| entry.how.is_slip()) {
            let dropped: Vec<String> = self.written.iter().map(|e| e.marker.clone()).collect();
            for marker in dropped {
                self.withdraw(&marker);
            }
        }
        if !open && !self.written.is_empty() {
            // A line is on its way in and no turn is open: nothing can tell yet which turn a second line
            // would join.
            return Vec::new();
        }
        // Every waiting message is looked up on every call: waiting lists are short. One the store does not
        // know is dropped here, and so is an unanswered slip the agent has answered since: no turn is spent on it.
        let waiting: Vec<(Waiting, Message)> = std::mem::take(&mut self.waiting)
            .into_iter()
            .filter(|entry| !(entry.again && facts.answered(&entry.id)))
            .filter_map(|entry| facts.message(&entry.id).map(|message| (entry, message)))
            .filter(|(_, m)| !m.withdrawn)
            .filter(|(_, m)| {
                self.retry_first != Some(m.id) || m.firing.is_some() || !facts.answered(&m.id)
            })
            // Asked here, where it would be written: a firing's end can be read, or its schedule changed, after it
            // was handed on.
            .filter(|(_, message)| message.firing.is_none() || facts.wanted(message))
            .collect();
        let quiet = self.quiet_until.is_some();
        // While a turn is being ended, or a hold lasts, nothing is slipped in.
        let shut = self.interrupting().is_some() || self.hold.is_some();
        // With no turn open one message starts the next: an unanswered slip, else a blocker, else a firing, else
        // the oldest. During a hold only the interrupter's message can, and it ends the hold: a firing set by the
        // interrupter is not their message.
        if !open {
            let candidates = || waiting.iter().enumerate().filter(|(_, (_, m))| !m.fyi);
            let starter = match &self.hold {
                Some(hold) => candidates().find(|(_, (entry, message))| {
                    message.from == hold.by
                        && entry.order().number() > hold.after
                        && message.firing.is_none()
                }),
                None => candidates()
                    .find(|(_, (_, m))| Some(m.id) == self.retry_first)
                    .or_else(|| candidates().find(|(_, (entry, _))| entry.again))
                    .or_else(|| candidates().find(|(_, (_, m))| urgent(m, facts)))
                    .or_else(|| candidates().find(|(_, (_, m))| m.firing.is_some()))
                    .or_else(|| candidates().next()),
            };
            let Some((place, (_, message))) = starter else {
                self.waiting
                    .extend(waiting.into_iter().map(|(entry, _)| entry));
                return Vec::new();
            };
            self.hold = None;
            let command = facts.is_command(message);
            let starter_peer = message.received_peer().cloned();
            let mut chosen = None;
            let mut fyis = Vec::new();
            for (index, (entry, message)) in waiting.into_iter().enumerate() {
                if index == place {
                    chosen = Some(entry);
                } else if message.fyi
                    && !command
                    && (message.received_peer().is_none()
                        || message.received_peer() == starter_peer.as_ref())
                {
                    fyis.push(entry);
                } else {
                    self.waiting.push(entry);
                }
            }
            if let Some(entry) = chosen {
                let how = if entry.again { How::Again } else { How::Start };
                return vec![self.write(entry, how, command, fyis)];
            }
            return Vec::new();
        }
        let starter = self.starter().and_then(|id| facts.message(id)).filter(|m| {
            // A firing or a bare command settles separately from ordinary messages.
            m.wants_answer() && m.firing.is_none() && !facts.is_command(m)
        });
        let mut actions = Vec::new();
        for (entry, message) in waiting {
            // Editing does not reset how long the message has waited through quiet.
            let since = entry
                .order
                .and_then(|id| facts.message(&id))
                .map_or(message.at, |old| old.at);
            let forced = now >= since.saturating_add(timeout_ms);
            // A firing, a person's command or a message from another install starts its own turn.
            if urgent(&message, facts)
                && message.firing.is_none()
                && message.received_peer().is_none()
                && !facts.is_command(&message)
                && !entry.again
                && !shut
                && (!quiet || forced)
            {
                let how = match &starter {
                    Some(starter)
                        if message.blocker
                            && message.wants_answer()
                            && message.from == starter.from =>
                    {
                        How::Addition {
                            starter: starter.id,
                        }
                    }
                    _ => How::Slip,
                };
                actions.push(self.write(entry, how, false, Vec::new()));
            } else {
                self.waiting.push(entry);
            }
        }
        actions
    }

    /// After a restart, once the output has been read to its end: write again, under the same marker, every
    /// line the harness never said it had.
    pub fn resume(&mut self) -> Vec<Action> {
        let unseen = self.written.iter().filter(|entry| !entry.received);
        unseen
            .map(|entry| Action::Write {
                marker: entry.marker.clone(),
                id: entry.id,
                how: entry
                    .addition_to
                    .map_or(entry.how, |starter| How::Addition { starter }),
                intro: entry.intro,
            })
            .collect()
    }

    /// Move delivery obligations, not pipe markers or harness state, into a fresh session.
    pub(crate) fn rollover(&mut self, facts: &dyn Facts, unsent: impl Fn(&str) -> bool) {
        let starter = self.active_or_pending_starter().copied();
        let mut next = Self::fresh(self.mark);
        next.seq = self.seq;
        next.retry_first = self.retry_first;
        if let Some(id) = starter.filter(|id| {
            unanswered(id, facts)
                || facts
                    .message(id)
                    .is_some_and(|m| m.firing.is_some() && facts.wanted(&m))
        }) {
            next.retry_first = Some(id);
            next.waiting.push(Waiting::new(id, false, false));
        }
        for id in self
            .turn
            .current()
            .into_iter()
            .flat_map(|t| &t.slipped)
            .copied()
            .filter(|id| unanswered(id, facts))
        {
            next.waiting.push(Waiting::new(id, false, false));
        }
        let mut fyis = Vec::new();
        for w in self.written.drain(..) {
            let unsent = unsent(&w.marker);
            fyis.extend(w.fyis.into_iter().map(|mut fyi| {
                fyi.editable &= unsent;
                fyi
            }));
            if next.waiting.iter().any(|e| e.id == w.id) || facts.answered(&w.id) {
                continue;
            }
            next.waiting.push(Waiting {
                id: w.id,
                again: w.how == How::Again,
                order: w.order,
                editable: false,
            });
        }
        next.waiting.append(&mut self.waiting);
        next.restore_fyis(fyis, true);
        *self = next;
    }

    /// Every message this agent holds that still wants an answer from it, each once.
    pub fn owed(&self, facts: &dyn Facts) -> Vec<MessageId> {
        let waiting = self.waiting.iter().map(|entry| &entry.id);
        let written = self.written.iter().map(|entry| &entry.id);
        let turn = self.turn.current().into_iter();
        let turn = turn.flat_map(|turn| turn.starter.iter().chain(&turn.slipped));
        let mut owed: Vec<MessageId> = Vec::new();
        for id in waiting.chain(written).chain(turn) {
            if !owed.contains(id) && unanswered(id, facts) {
                owed.push(*id);
            }
        }
        owed
    }

    /// A turn is open, or something is written and not yet taken.
    pub fn busy(&self) -> bool {
        self.open() || !self.written.is_empty()
    }

    /// A line atmd decided not to write: let the starter go, but keep its unsent context.
    pub fn forget(&mut self, marker: &str) {
        if let Some(entry) = self.unwrite(marker) {
            self.restore_fyis(entry.fyis, true);
        }
    }

    /// Record a write of message `id` under a new marker. A command goes as its bare text, so with no intro.
    fn write(&mut self, entry: Waiting, how: How, command: bool, fyis: Vec<Waiting>) -> Action {
        let id = entry.id;
        let intro = !how.is_slip() && !command && !self.introduced;
        self.seq += 1;
        let marker = format!("{:08x}-0000-4000-8000-{:012x}", self.seq, id.number());
        let (saved_how, addition_to) = match how {
            How::Addition { starter } => (How::Slip, Some(starter)),
            _ => (how, None),
        };
        self.written.push(Written {
            marker: marker.clone(),
            id,
            how: saved_how,
            addition_to,
            intro,
            fyis,
            received: false,
            order: entry.order,
            editable: entry.editable,
        });
        Action::Write {
            marker,
            id,
            how,
            intro,
        }
    }

    /// Take the written entry with this marker, if there is one.
    fn unwrite(&mut self, marker: &str) -> Option<Written> {
        let place = self.written.iter().position(|e| e.marker == marker)?;
        Some(self.written.remove(place))
    }
}

/// `message` is delivered as a blocker (`Message::urgent`).
fn urgent(message: &Message, facts: &dyn Facts) -> bool {
    let about = message.reply_to.as_ref().and_then(|id| facts.message(id));
    message.urgent(about.as_ref())
}

/// The store knows `id`, it wants an answer, and this agent has not given one.
fn unanswered(id: &MessageId, facts: &dyn Facts) -> bool {
    facts.message(id).is_some_and(|m| m.wants_answer()) && !facts.answered(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::address::Address;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};

    const TIMEOUT: u64 = 300_000;
    const NOTHING: [&str; 0] = [];

    /// The store as the tracker sees it: some messages, and the ids this agent has answered.
    struct World {
        messages: Vec<Message>,
        answered: HashSet<MessageId>,
    }

    impl Facts for World {
        fn is_command(&self, message: &Message) -> bool {
            message.command().is_some()
        }
        fn message(&self, id: &MessageId) -> Option<Message> {
            self.messages.iter().find(|m| &m.id == id).cloned()
        }

        fn answered(&self, id: &MessageId) -> bool {
            self.answered.contains(id)
        }
    }

    fn plain(number: u64) -> Message {
        Message {
            via_channel: None,
            origin: None,
            firing: None,
            id: MessageId::new(number).unwrap(),
            from: Address::Person("ada".into()),
            to: Address::Agent("reviewer".into()),
            body: "hi".into(),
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
            at: 0,
            sent_at: None,
        }
    }

    fn blocker(number: u64) -> Message {
        from(number, "@esme", true)
    }

    fn received(message: Message) -> Message {
        Message {
            from: Address::parse_wire("writer@south").unwrap(),
            origin: Some(serde_json::from_value(json!({
                "peer": "south", "store": "0123456789abcdef0123456789abcdef", "number": message.number(),
            })).unwrap()),
            ..message
        }
    }

    /// A typed message pointing back at an earlier one.
    fn follow_up(number: u64) -> Message {
        Message {
            reply_to: Some("m900".parse().unwrap()),
            ..plain(number)
        }
    }

    fn final_text(number: u64) -> Message {
        Message {
            final_text: true,
            ..follow_up(number)
        }
    }

    /// m900, which reviewer sent Ada: the message `follow_up` and `final_text` point at.
    fn asked(blocker: bool) -> Message {
        Message {
            id: "m900".parse().unwrap(),
            from: Address::Agent("reviewer".into()),
            to: Address::Person("ada".into()),
            blocker,
            ..plain(900)
        }
    }

    fn notice(number: u64) -> Message {
        Message {
            notice: true,
            ..plain(number)
        }
    }

    /// A tracker, the world it asks, and the marker of each id's latest write. Calls go in by message id;
    /// actions come out as short strings: `start m1 intro`, `slip m2`, `again m2`, `answer m1: text`,
    /// `drop m1: why`.
    struct Bench {
        tracker: Tracker,
        world: World,
        markers: HashMap<String, String>,
    }

    impl Bench {
        fn new(messages: Vec<Message>) -> Bench {
            Bench {
                tracker: Tracker::fresh(0),
                world: World {
                    messages,
                    answered: HashSet::new(),
                },
                markers: HashMap::new(),
            }
        }

        fn show(&mut self, actions: Vec<Action>) -> Vec<String> {
            let mut shown = Vec::new();
            for action in actions {
                shown.push(match action {
                    Action::Write {
                        marker,
                        id,
                        how,
                        intro,
                    } => {
                        self.markers.insert(id.to_string(), marker);
                        let how = match how {
                            How::Start => "start",
                            How::Slip => "slip",
                            How::Addition { .. } => "addition",
                            How::Again => "again",
                        };
                        format!("{how} {id}{}", if intro { " intro" } else { "" })
                    }
                    Action::Answer {
                        to,
                        also_answers,
                        text,
                        error,
                        by,
                    } => {
                        let mut shown = format!("answer {to}: {text}");
                        for id in also_answers {
                            shown += &format!(" (also {id})");
                        }
                        if let Some(error) = error {
                            shown += &format!(" (error: {error})");
                        }
                        if let Some(by) = by {
                            shown += &format!(" (interrupted by {by})");
                        }
                        shown
                    }
                    Action::Drop { id, why } => format!("drop {id}: {why}"),
                });
            }
            shown
        }

        fn offer(&mut self, id: &str) {
            let message = self
                .world
                .message(&id.parse().unwrap())
                .expect("a message of this world");
            self.tracker.offer(&message);
        }

        fn due(&mut self, now: u64) -> Vec<String> {
            let actions = self.tracker.due(now, TIMEOUT, &self.world);
            self.show(actions)
        }

        fn event(&mut self, event: Event) -> Vec<String> {
            let actions = self.tracker.event(event, &self.world);
            self.show(actions)
        }

        fn received(&mut self, id: &str) -> Vec<String> {
            let marker = self.markers[id].clone();
            self.event(Event::Received { marker })
        }

        fn taken(&mut self, id: &str) -> Vec<String> {
            let marker = self.markers[id].clone();
            self.event(Event::Taken { marker })
        }

        fn refused(&mut self, id: &str, why: &str) -> Vec<String> {
            let marker = self.markers[id].clone();
            self.event(Event::Refused {
                marker,
                why: why.into(),
            })
        }

        fn answered(&mut self, text: &str) -> Vec<String> {
            self.event(Event::Answered {
                text: text.into(),
                error: None,
            })
        }

        /// The turn ends as an interrupted one does: in an error.
        fn aborted(&mut self) -> Vec<String> {
            self.event(Event::Answered {
                text: String::new(),
                error: Some("aborted".into()),
            })
        }

        /// Offer `id` to an idle agent and have the harness take it, so a turn it started is open.
        fn open(&mut self, id: &str) {
            self.offer(id);
            let wrote = self.due(0);
            assert_eq!(wrote.len(), 1, "{wrote:?}");
            assert!(wrote[0].starts_with(&format!("start {id}")), "{wrote:?}");
            self.taken(id);
        }
    }

    #[test]
    fn idle_message_starts_a_turn_and_the_intro_comes_once() {
        let mut b = Bench::new(vec![plain(1), plain(17)]);
        assert!(!b.tracker.busy());
        b.offer("m1");
        assert!(!b.tracker.busy());
        assert_eq!(b.due(0), ["start m1 intro"]);
        assert_eq!(b.markers["m1"], "00000001-0000-4000-8000-000000000001");
        assert!(b.tracker.busy());
        assert_eq!(b.taken("m1"), NOTHING);
        assert!(b.tracker.busy());
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert!(!b.tracker.busy());

        b.offer("m17");
        assert_eq!(b.due(0), ["start m17"]);
        assert_eq!(b.markers["m17"], "00000002-0000-4000-8000-000000000011");
    }

    #[test]
    fn fyi_context_follows_the_start_frame_through_resume_and_withdrawal() {
        let fyi = |number| Message {
            fyi: true,
            ..plain(number)
        };
        let mut b = Bench::new(vec![fyi(1), fyi(2), command(3, "/clear"), plain(4), fyi(5)]);
        b.offer("m1");
        b.offer("m2");
        assert_eq!(b.due(TIMEOUT * 10), NOTHING);
        assert!(b.tracker.idle());
        assert!(b.tracker.owed(&b.world).is_empty());
        b.open("m3");
        assert_eq!(b.tracker.fyis(&b.markers["m3"]).count(), 0);
        assert_eq!(b.answered("clear"), ["answer m3: clear"]);
        b.offer("m4");
        b.offer("m5"); // Queued after the waking message, but still context for that turn.
        assert_eq!(b.due(0), ["start m4 intro"]);
        let marker = b.markers["m4"].clone();
        let ids: Vec<MessageId> = ["m1", "m2", "m5"].map(|id| id.parse().unwrap()).into();
        let saved = serde_json::to_vec(&b.tracker).unwrap();
        b.tracker = serde_json::from_slice(&saved).unwrap();
        assert_eq!(b.tracker.fyis(&marker).collect::<Vec<_>>(), ids);
        let actions = b.tracker.resume();
        assert_eq!(b.show(actions), ["start m4 intro"]);
        b.tracker.withdraw_unsent(&marker);
        assert_eq!(b.due(0), ["start m4 intro"]);
        assert_eq!(b.tracker.fyis(&b.markers["m4"]).collect::<Vec<_>>(), ids);
        b.taken("m4");
        assert!(b.tracker.untaken().is_empty());
        assert_eq!(b.answered("wake"), ["answer m4: wake"]);
        assert_eq!(b.due(0), NOTHING);
    }

    #[test]
    fn a_received_fyi_waits_for_a_starter_from_its_own_peer() {
        let mut east = received(Message {
            fyi: true,
            ..plain(2)
        });
        east.origin = Some(
            serde_json::from_value(json!({
                "peer":"east", "store":"0123456789abcdef0123456789abcdef", "number":2,
            }))
            .unwrap(),
        );
        east.from = Address::parse_wire("writer@east").unwrap();
        let mut later = east.clone();
        later.id = "m5".parse().unwrap();
        later.fyi = false;
        let same = |n| {
            received(Message {
                fyi: true,
                ..plain(n)
            })
        };
        let mut b = Bench::new(vec![same(1), east, received(plain(3)), plain(4), later]);
        for id in ["m1", "m2", "m3"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["start m3 intro"]);
        assert_eq!(
            b.tracker.fyis(&b.markers["m3"]).collect::<Vec<_>>(),
            ["m1".parse().unwrap()]
        );
        b.taken("m3");
        b.answered("done");
        b.open("m4");
        assert_eq!(b.tracker.fyis(&b.markers["m4"]).count(), 0);
        b.answered("done");
        b.offer("m5");
        assert_eq!(b.due(0), ["start m5"]);
        assert_eq!(
            b.tracker.fyis(&b.markers["m5"]).collect::<Vec<_>>(),
            ["m2".parse().unwrap()]
        );
    }

    #[test]
    fn rollover_keeps_fyis_editable_only_when_their_frame_is_unsent() {
        for unsent in [true, false] {
            let fyi = Message {
                fyi: true,
                ..plain(1)
            };
            let id = fyi.id;
            let mut b = Bench::new(vec![fyi, plain(2)]);
            b.offer("m1");
            b.offer("m2");
            assert_eq!(b.due(0), ["start m2 intro"]);
            b.tracker.rollover(&b.world, |_| unsent);
            assert!(b.tracker.untaken().contains(&id));
            assert_eq!(b.tracker.edit_place(id), unsent.then_some(None));
        }
    }

    #[test]
    fn rollover_retries_unanswered_starter_first_and_preserves_untaken_messages() {
        for answered in [false, true] {
            let mut b = Bench::new(vec![plain(1), blocker(2), plain(3)]);
            b.open("m1");
            b.offer("m2");
            assert_eq!(b.due(10), ["slip m2"]);
            b.offer("m3");
            if answered {
                b.world.answered.insert("m1".parse().unwrap());
            }
            b.tracker.rollover(&b.world, |_| false);
            if !answered {
                assert_eq!(b.due(11), ["start m1 intro"]);
                b.taken("m1");
                b.answered("done");
            }
            assert_eq!(
                b.due(12),
                [if answered {
                    "start m2 intro"
                } else {
                    "start m2"
                }]
            );
            b.taken("m2");
            b.answered("two");
            assert_eq!(b.due(13), ["start m3"]);
        }
    }

    fn command(number: u64, body: &str) -> Message {
        Message {
            body: body.into(),
            ..blocker(number)
        }
    }

    #[test]
    fn a_command_waits_for_idle_and_goes_without_the_intro() {
        // Sent as a blocker, so it would be slipped in were it not a command.
        let mut b = Bench::new(vec![plain(1), command(2, "/compact"), plain(3)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.due(TIMEOUT * 10), NOTHING);
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert_eq!(b.due(TIMEOUT * 10), ["start m2"]);
        b.taken("m2");
        assert_eq!(b.answered(""), ["answer m2: "]);
        // The first line the agent is shown in words still carries the intro.
        let mut b = Bench::new(vec![command(2, "/model sonnet"), plain(3)]);
        b.offer("m2");
        assert_eq!(b.due(0), ["start m2"]);
        b.taken("m2");
        b.answered("Set model");
        b.offer("m3");
        assert_eq!(b.due(1), ["start m3 intro"]);
    }

    #[test]
    fn an_agents_slash_line_is_a_message() {
        let mut slash = command(2, "/clear");
        slash.from = Address::Agent("boss".into());
        let mut b = Bench::new(vec![plain(1), slash]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
    }

    #[test]
    fn a_reset_brings_the_intro_back() {
        let mut b = Bench::new(vec![plain(1), command(2, "/clear"), plain(3)]);
        b.open("m1");
        b.answered("one");
        b.offer("m2");
        assert_eq!(b.due(1), ["start m2"]);
        b.taken("m2");
        assert_eq!(b.event(Event::Reset), NOTHING);
        b.answered("");
        b.offer("m3");
        assert_eq!(b.due(2), ["start m3 intro"]);
    }

    #[test]
    fn a_plain_message_waits_for_the_turn_to_end() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.due(TIMEOUT * 10), NOTHING);
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert_eq!(b.due(TIMEOUT * 10), ["start m2"]);
    }

    #[test]
    fn a_blocker_is_slipped_into_an_open_turn() {
        // m5 answers reviewer's blocker m900, so it is urgent though not a blocker itself; m6 answers a plain one.
        let mut b = Bench::new(vec![
            plain(1),
            blocker(2),
            plain(3),
            blocker(4),
            final_text(5),
            asked(true),
        ]);
        b.open("m1");
        for id in ["m2", "m3", "m4", "m5"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["slip m2", "slip m4", "slip m5"]);
        assert_eq!(b.due(0), NOTHING);

        let mut b = Bench::new(vec![plain(1), follow_up(2), asked(false)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(
            b.due(0),
            NOTHING,
            "an answer to a plain message waits for the turn to end"
        );
    }

    #[test]
    fn nothing_is_slipped_while_a_start_is_in_flight() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.offer("m1");
        assert_eq!(b.due(0), ["start m1 intro"]);
        b.offer("m2");
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.received("m1"), NOTHING);
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.taken("m1"), NOTHING);
        assert_eq!(b.due(0), ["slip m2"]);
    }

    #[test]
    fn a_blocker_waits_while_quiet_and_is_forced_at_the_timeout() {
        let sent_at_1000 = Message {
            at: 1_000,
            ..blocker(2)
        };
        let mut b = Bench::new(vec![plain(1), sent_at_1000]);
        b.open("m1");
        b.tracker.quiet(Some(10_000_000));
        b.offer("m2");
        assert_eq!(b.due(1_000), NOTHING);
        assert_eq!(b.due(1_000 + TIMEOUT - 1), NOTHING);
        assert_eq!(b.due(1_000 + TIMEOUT), ["slip m2"]);
    }

    #[test]
    fn quiet_ends_with_the_turn() {
        let mut b = Bench::new(vec![plain(1), plain(2), blocker(3)]);
        b.open("m1");
        b.tracker.quiet(Some(10_000_000));
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        b.open("m2");
        b.offer("m3");
        assert_eq!(b.due(1), ["slip m3"]);
    }

    #[test]
    fn quiet_ends_when_its_time_is_up() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.open("m1");
        b.tracker.quiet(Some(500));
        b.offer("m2");
        assert_eq!(b.due(499), NOTHING);
        assert_eq!(b.due(500), ["slip m2"]);
    }

    #[test]
    fn quiet_with_no_turn_is_cleared() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.tracker.quiet(Some(10_000_000));
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(1), ["slip m2"]);
    }

    #[test]
    fn one_message_per_turn_blockers_ahead_then_oldest() {
        let mut b = Bench::new(vec![plain(1), plain(2), blocker(3), blocker(4)]);
        for id in ["m1", "m2", "m3", "m4"] {
            b.offer(id);
        }
        let mut order = Vec::new();
        for id in ["m3", "m4", "m1", "m2"] {
            let wrote = b.due(0);
            assert_eq!(
                b.due(0),
                NOTHING,
                "one write, then nothing until it is taken"
            );
            b.taken(id);
            b.answered("ok");
            order.extend(wrote);
        }
        assert_eq!(
            order,
            ["start m3 intro", "start m4", "start m1", "start m2"]
        );
        assert_eq!(b.due(0), NOTHING);
    }

    /// A firing of schedule s3 set by Ada for Ada.
    fn firing(number: u64) -> Message {
        Message {
            firing: Some(atm_core::message::Firing {
                schedule: "s3".parse().unwrap(),
                for_: Address::Person("ada".into()),
                due: 0,
                attempt: 1,
                check: None,
            }),
            ..plain(number)
        }
    }

    impl Bench {
        fn offer_firing(&mut self, id: &str) {
            let message = self
                .world
                .message(&id.parse().unwrap())
                .expect("a message of this world");
            self.tracker.offer_firing(&message);
        }
    }

    #[test]
    fn a_start_acknowledged_after_the_first_step_owns_the_turn_and_its_answer() {
        for first in [plain(1), firing(1), received(plain(1))] {
            let id = first.id;
            let is_firing = first.firing.is_some();
            let peer = first.received_peer().cloned();
            let mut b = Bench::new(vec![first, plain(2)]);
            if is_firing {
                b.offer_firing("m1");
            } else {
                b.offer("m1");
            }
            assert_eq!(b.due(0), ["start m1 intro"]);
            b.tracker.begin_own();
            assert_eq!(b.tracker.active_or_pending_starter(), Some(&id));
            assert_eq!(
                b.tracker
                    .active_or_pending_starter()
                    .and_then(|id| b.world.message(id))
                    .and_then(|m| m.received_peer().cloned()),
                peer,
                "the peer is known before the receipt even though a step opened the turn",
            );
            assert_eq!(
                b.tracker.starter(),
                None,
                "the pending line is still unconfirmed"
            );
            b.taken("m1");
            assert_eq!(b.tracker.starter(), Some(&id));
            assert_eq!(b.answered("done"), ["answer m1: done"]);
            assert_eq!(b.tracker.active_or_pending_starter(), None);
            b.offer("m2");
            assert_eq!(b.due(1), ["start m2"]);
        }
    }

    #[test]
    fn a_local_failure_notice_with_a_peer_address_can_start_or_slip_without_fencing() {
        let from = Address::parse_wire("writer@south").unwrap();
        let local_notice = Message {
            from: from.clone(),
            reply_to: Some("m900".parse().unwrap()),
            ..notice(2)
        };
        let mut alone = Bench::new(vec![local_notice.clone()]);
        alone.offer("m2");
        assert_eq!(alone.due(0), ["start m2 intro"]);
        assert!(alone
            .tracker
            .active_or_pending_starter()
            .and_then(|id| alone.world.message(id))
            .unwrap()
            .received_peer()
            .is_none());

        let outbound = Message {
            to: from,
            ..asked(true)
        };
        let remote_notice = received(Message {
            id: "m3".parse().unwrap(),
            ..local_notice.clone()
        });
        let mut busy = Bench::new(vec![plain(1), local_notice, remote_notice, outbound]);
        busy.open("m1");
        busy.offer("m2");
        busy.offer("m3");
        assert_eq!(busy.due(0), ["slip m2"]);
        busy.taken("m2");
        busy.answered("done");
        assert_eq!(busy.due(1), ["start m3"]);
        assert_eq!(
            busy.tracker
                .active_or_pending_starter()
                .and_then(|id| busy.world.message(id))
                .unwrap()
                .received_peer()
                .unwrap()
                .as_str(),
            "south"
        );
    }

    #[test]
    fn a_second_interrupt_keeps_the_entire_existing_hold() {
        let mut b = Bench::new(vec![plain(1), blocker(2), plain(3)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        let by = Address::Person("first".into());
        b.tracker
            .interrupt(by.clone(), Some(5_000), Some(("int".into(), 1_000)));
        b.event(Event::Kept {
            marker: b.markers["m2"].clone(),
        });
        let first = b.tracker.hold().unwrap().clone();
        b.offer("m3");
        b.tracker
            .interrupt(Address::Person("second".into()), Some(9_000), None);
        assert_eq!(b.tracker.hold(), Some(&first));
        assert_eq!(first.after, 2);
        assert_eq!(first.kept, ["m2".parse().unwrap()]);
        assert_eq!(b.tracker.interrupting(), Some(&by));
    }

    #[test]
    fn legacy_open_turn_with_stale_idle_timestamp_recovers_its_pending_interrupt() {
        let legacy = json!({
            "waiting": [], "written": [], "quiet_until": null, "introduced": true,
            "seq": 1, "mark": 1, "refused": {},
            "turn": {"starter":"m1", "slipped":[]}, "idle_since": 123,
            "interrupting": "@ada", "interrupted":"m1", "control":"Answered", "expires":500
        });
        let mut b = Bench::new(vec![plain(1)]);
        b.tracker = serde_json::from_value(legacy).unwrap();
        assert!(b.tracker.open());
        assert_eq!(b.tracker.control(), Some(&Control::Answered));
        assert!(serde_json::to_value(&b.tracker).unwrap()["idle_since"].is_null());
        assert_eq!(
            b.aborted(),
            ["answer m1:  (error: aborted) (interrupted by @ada)"]
        );
    }

    #[test]
    fn a_firing_goes_ahead_of_ordinary_messages_and_behind_blockers() {
        let mut b = Bench::new(vec![plain(1), plain(2), blocker(3), firing(4)]);
        for id in ["m1", "m2", "m3"] {
            b.offer(id);
        }
        b.offer_firing("m4");
        let mut order = Vec::new();
        for id in ["m3", "m4", "m1", "m2"] {
            order.extend(b.due(0));
            b.taken(id);
            b.answered("ok");
        }
        assert_eq!(
            order,
            ["start m3 intro", "start m4", "start m1", "start m2"]
        );
    }

    #[test]
    fn a_firing_comes_only_from_the_scheduler_and_never_twice() {
        // Stored before this run began: the mark does not keep it out, and a second hand-on is ignored.
        let mut b = Bench::new(vec![firing(1), plain(2)]);
        b.tracker = Tracker::fresh(5);
        b.offer_firing("m1");
        b.offer_firing("m1");
        assert_eq!(b.due(0), ["start m1 intro"]);
        b.offer_firing("m1");
        b.taken("m1");
        b.offer_firing("m1");
        assert_eq!(b.answered("done"), ["answer m1: done"]);
        assert_eq!(b.due(0), NOTHING);
        // The ordinary way in (routing, the replay after a restart) passes a firing by.
        let mut b = Bench::new(vec![firing(1)]);
        b.offer("m1");
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.tracker.mark(), 1);
    }

    #[test]
    fn a_firing_is_never_slipped_into_a_running_turn() {
        let mut b = Bench::new(vec![plain(1), firing(2)]);
        b.open("m1");
        b.offer_firing("m2");
        assert_eq!(b.due(10 * TIMEOUT), NOTHING);
        assert_eq!(b.answered("ok"), ["answer m1: ok"]);
        assert_eq!(b.due(10 * TIMEOUT), ["start m2"]);
    }

    #[test]
    fn a_firing_set_by_the_interrupter_does_not_end_their_hold() {
        let mut b = Bench::new(vec![plain(1), firing(2), plain(3)]);
        b.open("m1");
        b.tracker
            .interrupt(Address::Person("ada".into()), Some(5_000), None);
        b.aborted();
        b.offer_firing("m2");
        assert_eq!(b.due(0), NOTHING, "held: the firing is not Ada's message");
        b.offer("m3");
        assert_eq!(b.due(0), ["start m3"]);
        b.taken("m3");
        b.answered("ok");
        assert_eq!(b.due(0), ["start m2"]);
    }

    #[test]
    fn the_final_text_answers_the_starter_and_its_taken_additions_after_restart() {
        let mut b = Bench::new(vec![
            plain(1),
            from(2, "@ada", true),
            from(3, "@ada", true),
            blocker(4),
        ]);
        b.open("m1");
        for id in ["m2", "m3", "m4"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["addition m2", "addition m3", "slip m4"]);
        b.taken("m2");
        b.taken("m4");
        let checkpoint = serde_json::to_value(&b.tracker).unwrap();
        // A daemon without addition support can still read the written mode as a slip.
        assert_eq!(checkpoint["written"][0]["how"], "Slip");
        assert_eq!(checkpoint["written"][0]["addition_to"], "m1");
        b.tracker = serde_json::from_value(checkpoint).unwrap();
        assert_eq!(
            b.tracker.resume(),
            [Action::Write {
                marker: b.markers["m3"].clone(),
                id: "m3".parse().unwrap(),
                how: How::Addition {
                    starter: "m1".parse().unwrap()
                },
                intro: false,
            }]
        );
        b.taken("m3");
        assert_eq!(b.answered("done"), ["answer m1: done (also m2) (also m3)"]);
        b.world
            .answered
            .extend(["m2", "m3"].map(|id| id.parse::<MessageId>().unwrap()));
        assert_eq!(b.due(0), ["again m4"]);
    }

    #[test]
    fn an_addition_without_a_final_answer_still_gets_a_turn() {
        let mut b = Bench::new(vec![plain(1), from(2, "@ada", true)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["addition m2"]);
        b.taken("m2");
        b.world.answered.insert("m1".parse().unwrap());
        assert_eq!(b.answered("  "), NOTHING);
        assert_eq!(b.due(0), ["again m2"]);
    }

    #[test]
    fn an_interrupted_or_failed_turn_does_not_settle_its_additions() {
        for interrupted in [false, true] {
            let mut b = Bench::new(vec![plain(1), from(2, "@ada", true)]);
            b.open("m1");
            b.offer("m2");
            assert_eq!(b.due(0), ["addition m2"]);
            b.taken("m2");
            if interrupted {
                b.tracker
                    .interrupt(Address::Agent("chief".into()), None, None);
                assert_eq!(
                    b.aborted(),
                    ["answer m1:  (error: aborted) (interrupted by chief)"]
                );
            } else {
                let failed = Event::Answered {
                    text: String::new(),
                    error: Some("overloaded".into()),
                };
                assert_eq!(b.event(failed), ["answer m1:  (error: overloaded)"]);
            }
            assert_eq!(b.due(0), ["again m2"]);
            b.taken("m2");
            assert_eq!(b.answered("done"), ["answer m2: done"]);
        }
    }

    #[test]
    fn an_addition_taken_too_late_does_not_join_another_starters_answer() {
        let mut b = Bench::new(vec![plain(1), blocker(2), from(3, "@ada", true)]);
        b.open("m1");
        b.offer("m2");
        b.offer("m3");
        assert_eq!(b.due(0), ["slip m2", "addition m3"]);
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        b.taken("m2");
        b.taken("m3");
        assert_eq!(b.answered("two"), ["answer m2: two"]);
        assert_eq!(b.due(0), ["again m3"]);
    }

    #[test]
    fn a_turn_started_by_a_final_text_answers_nobody() {
        let mut b = Bench::new(vec![final_text(1)]);
        b.open("m1");
        assert_eq!(b.answered("thanks"), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn a_turn_started_by_a_typed_message_pointing_back_answers_it() {
        let mut b = Bench::new(vec![follow_up(1)]);
        b.open("m1");
        assert_eq!(b.answered("and also"), ["answer m1: and also"]);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn a_turn_started_by_a_notice_answers_nobody() {
        let mut b = Bench::new(vec![notice(1)]);
        b.open("m1");
        assert_eq!(b.answered("noted"), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn an_agents_starter_already_answered_gets_no_second_reply() {
        let mut b = Bench::new(vec![Message {
            from: Address::Agent("writer".into()),
            ..plain(1)
        }]);
        b.open("m1");
        b.world.answered.insert("m1".parse().unwrap());
        assert_eq!(b.answered("as I said"), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn after_replying_to_an_agent_starter_the_final_anchors_on_the_first_unanswered_addition() {
        let mut b = Bench::new(vec![
            from(1, "writer", false),
            from(2, "writer", true),
            from(3, "writer", true),
            from(4, "writer", true),
        ]);
        b.open("m1");
        for id in ["m2", "m3", "m4"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["addition m2", "addition m3", "addition m4"]);
        for id in ["m2", "m3", "m4"] {
            b.taken(id);
        }
        for id in ["m1", "m2"] {
            b.world.answered.insert(id.parse().unwrap());
        }
        assert_eq!(
            b.answered("final"),
            ["answer m3: final (also m2) (also m4)"]
        );
        // The store omits the already-answered m2 and settles the rest.
        b.world
            .answered
            .extend(["m3", "m4"].map(|id| id.parse::<MessageId>().unwrap()));
        assert_eq!(b.due(0), NOTHING);
    }

    #[test]
    fn unanswered_slip_gets_the_next_turn_ahead_of_everything() {
        let mut b = Bench::new(vec![plain(1), plain(2), blocker(3), blocker(4), blocker(5)]);
        b.open("m1");
        for id in ["m2", "m3", "m4"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["slip m3", "slip m4"]);
        b.taken("m3");
        b.taken("m4");
        b.offer("m5");
        assert_eq!(b.answered("one"), ["answer m1: one"]);

        assert_eq!(b.due(0), ["again m3"]);
        b.taken("m3");
        assert_eq!(b.answered("three"), ["answer m3: three"]);
        assert_eq!(b.due(0), ["again m4"]);
        b.taken("m4");
        assert_eq!(b.answered("four"), ["answer m4: four"]);
        assert_eq!(b.due(0), ["start m5"]);
        b.taken("m5");
        assert_eq!(b.answered("five"), ["answer m5: five"]);
        assert_eq!(b.due(0), ["start m2"]);
    }

    #[test]
    fn an_answered_slip_is_not_asked_again() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        b.world.answered.insert("m2".parse().unwrap());
        assert_eq!(b.answered("done"), ["answer m1: done"]);
        assert_eq!(b.due(0), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn a_slipped_final_text_is_never_asked_again() {
        let mut b = Bench::new(vec![plain(1), final_text(2), asked(true)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        assert_eq!(b.answered("done"), ["answer m1: done"]);
        assert_eq!(b.due(0), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn a_slipped_answer_to_a_blocker_is_not_asked_again() {
        // A late answer to reviewer's blocker m900, slipped into a turn: it was seen, nobody waits on it, so it
        // gets no turn of its own.
        let mut b = Bench::new(vec![plain(1), follow_up(2), asked(true)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        assert_eq!(b.answered("done"), ["answer m1: done"]);
        assert_eq!(b.due(0), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn a_slipped_answer_sent_as_a_blocker_is_asked_again() {
        // Ada answers reviewer's m900 with --blocker: Ada is waiting, so it is asked again. Whether m900 was a
        // blocker (a counter-question) or not makes no difference.
        for asked_blocker in [false, true] {
            let answer = Message {
                blocker: true,
                ..follow_up(2)
            };
            let mut b = Bench::new(vec![from(1, "@esme", false), answer, asked(asked_blocker)]);
            b.open("m1");
            b.offer("m2");
            assert_eq!(b.due(0), ["slip m2"]);
            b.taken("m2");
            assert_eq!(b.answered("done"), ["answer m1: done"]);
            assert_eq!(b.due(0), ["again m2"]);
            b.taken("m2");
            assert_eq!(b.answered("yes"), ["answer m2: yes"]);
            assert_eq!(b.due(0), NOTHING);
        }
    }

    #[test]
    fn late_slip_starts_its_own_turn() {
        let mut b = Bench::new(vec![plain(1), blocker(2), plain(3)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        assert_eq!(b.answered("first"), ["answer m1: first"]);
        assert!(b.tracker.busy(), "the slip is still on its way in");
        b.offer("m3");
        assert_eq!(b.due(0), NOTHING);

        assert_eq!(b.taken("m2"), NOTHING);
        assert_eq!(b.due(0), NOTHING);
        assert_eq!(b.answered("second"), ["answer m2: second"]);
        assert_eq!(b.due(0), ["start m3"]);
    }

    #[test]
    fn an_error_or_empty_text_is_passed_on() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        let failed = Event::Answered {
            text: String::new(),
            error: Some("overloaded".into()),
        };
        assert_eq!(
            b.tracker.event(failed, &b.world),
            [Action::Answer {
                to: "m1".parse().unwrap(),
                also_answers: Vec::new(),
                text: String::new(),
                error: Some("overloaded".into()),
                by: None,
            }]
        );

        b.open("m2");
        let empty = Event::Answered {
            text: String::new(),
            error: None,
        };
        assert_eq!(
            b.tracker.event(empty, &b.world),
            [Action::Answer {
                to: "m2".parse().unwrap(),
                also_answers: Vec::new(),
                text: String::new(),
                error: None,
                by: None,
            }]
        );
    }

    fn from(number: u64, sender: &str, blocker: bool) -> Message {
        Message {
            from: sender.parse().expect("an address"),
            blocker,
            ..plain(number)
        }
    }

    #[test]
    fn an_interrupt_ends_the_turn_for_its_interrupter_and_holds_the_rest() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![
            plain(1),
            blocker(2),
            from(3, "chief", true),
            follow_up(5),
            plain(7),
            asked(true),
        ]);
        b.open("m1");
        b.offer("m2");
        b.offer("m5");
        assert_eq!(b.due(0), ["slip m2", "slip m5"]);
        b.taken("m2");
        b.taken("m5");
        b.tracker.interrupt(ada.clone(), Some(120_000), None);
        assert_eq!(b.tracker.interrupting(), Some(&ada));
        // While the turn ends nothing is slipped in, not even a blocker.
        b.offer("m3");
        assert_eq!(b.due(0), NOTHING);
        let end = b.event(Event::Answered {
            text: String::new(),
            error: Some("aborted".into()),
        });
        assert_eq!(end, ["answer m1:  (error: aborted) (interrupted by @ada)"]);
        assert_eq!(b.tracker.interrupting(), None);
        // Held: neither the slips the turn left unanswered (the blocker m2, and m5, urgent only because it answers
        // one, which an ordinary end would not ask again) nor chief's blocker, nor Ada's own m2 from before.
        assert_eq!(b.due(1_000), NOTHING);
        assert_eq!(b.tracker.hold().map(|h| h.until), Some(120_000));
        // Ada's next message starts the next turn, ahead of all of it, and ends the hold.
        b.offer("m7");
        assert_eq!(b.due(1_000), ["start m7"]);
        assert_eq!(b.tracker.hold(), None);
        b.taken("m7");
        assert_eq!(b.answered("seven"), ["answer m7: seven"]);
        // Then what waits is delivered as after any turn.
        assert_eq!(b.due(1_000), ["again m2"]);
    }

    fn aborted() -> Event {
        Event::Answered {
            text: String::new(),
            error: Some(ABORTED.into()),
        }
    }

    #[test]
    fn a_slip_the_harness_starts_before_it_reads_the_interrupt_waits_again_under_the_hold() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![plain(1), from(2, "chief", true), plain(3)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.received("m2");
        b.tracker
            .interrupt(ada.clone(), Some(120_000), Some(("int".into(), 10_000)));
        // The turn ends on its own before the harness reads the interrupt: its sender has the answer.
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        // Until the harness answers, nothing is written, not even Ada's own message: the interrupt would end
        // the turn it began.
        b.offer("m3");
        assert_eq!(b.due(1_000), NOTHING);
        // The harness starts the slip it held, then reads the interrupt, which ends that turn instead.
        b.taken("m2");
        assert!(b.tracker.answered("int", false, true));
        assert_eq!(b.event(aborted()), NOTHING);
        assert_eq!(b.tracker.interrupting(), None);
        // The slip waits again, under the hold: Ada speaks first.
        assert_eq!(b.due(1_000), ["start m3"]);
        b.taken("m3");
        assert_eq!(b.answered("three"), ["answer m3: three"]);
        assert_eq!(b.due(1_000), ["again m2"]);
    }

    #[test]
    fn an_interrupt_line_never_answered_holds_up_delivery_only_until_its_request_gives_up() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![plain(1), plain(2), from(3, "chief", false)]);
        b.open("m1");
        b.tracker
            .interrupt(ada.clone(), Some(120_000), Some(("int".into(), 10_000)));
        b.offer("m2");
        assert_eq!(b.due(9_999), NOTHING);
        // Given up: the turn still ends as its interrupter's, and nothing is slipped into it.
        assert_eq!(b.due(10_000), NOTHING);
        assert_eq!(
            b.tracker.control(),
            None,
            "the next interrupt writes a fresh line"
        );
        assert_eq!(b.tracker.interrupting(), Some(&ada));
        assert!(!b.tracker.answered("int", false, true), "too late");
        // The turn ends on its own: delivery goes on, Ada's message first under the hold.
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        b.offer("m3");
        assert_eq!(b.due(10_000), ["start m2"]);
    }

    #[test]
    fn a_slip_the_harness_dropped_without_saying_so_waits_again_once_its_turn_has_ended() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![plain(1), from(2, "chief", true), plain(3)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.received("m2");
        b.tracker
            .interrupt(ada, Some(120_000), Some(("int".into(), 10_000)));
        // The harness says yes and ends the turn, but its word that it dropped m2 never comes.
        assert!(b.tracker.answered("int", false, true));
        assert_eq!(
            b.event(aborted()),
            ["answer m1:  (error: aborted) (interrupted by @ada)"]
        );
        b.offer("m3");
        assert_eq!(b.due(1_000), NOTHING, "m2 may yet be taken");
        // atmd restarts: the wait goes on from its saved state (the harness never says it has m2 again).
        let saved = serde_json::to_string(&b.tracker).unwrap();
        b.tracker = serde_json::from_str(&saved).unwrap();
        assert!(
            b.tracker.resume().is_empty(),
            "m2 was received: not written again"
        );
        assert_eq!(b.due(1_000 + UNTAKEN_MS - 1), NOTHING);
        // Given back: Ada's message first, under the hold, then m2 again.
        assert_eq!(b.due(1_000 + UNTAKEN_MS), ["start m3"]);
        b.taken("m3");
        assert_eq!(b.answered("three"), ["answer m3: three"]);
        assert_eq!(b.due(20_000), ["start m2"]);
    }

    #[test]
    fn a_yes_with_no_turn_end_is_waited_on_only_until_its_request_gives_up() {
        let mut b = Bench::new(vec![plain(1), from(2, "chief", true)]);
        b.open("m1");
        b.tracker.interrupt(
            Address::Agent("chief".into()),
            None,
            Some(("int".into(), 10_000)),
        );
        assert!(b.tracker.answered("int", false, true));
        b.offer("m2");
        assert_eq!(b.due(9_999), NOTHING, "the turn is being ended");
        // It never ends: the turn goes on as any other, and takes the slip.
        assert_eq!(b.due(10_000), ["slip m2"]);
        assert_eq!(b.tracker.interrupting(), None);
        assert_eq!(
            b.tracker.control(),
            None,
            "the next interrupt writes a fresh line"
        );
    }

    #[test]
    fn what_the_harness_kept_from_the_hold_is_counted_until_it_has_run() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![plain(1), from(2, "chief", true)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.received("m2");
        b.tracker
            .interrupt(ada, Some(120_000), Some(("int".into(), 10_000)));
        let marker = b.markers["m2"].clone();
        b.event(Event::Kept { marker });
        let kept = |b: &Bench| b.tracker.hold().map(|hold| hold.kept.clone());
        assert_eq!(kept(&b), Some(vec!["m2".parse().unwrap()]));
        assert!(b.tracker.answered("int", false, true));
        b.event(aborted());
        // The harness runs m2 next: still ahead of Ada's next message.
        b.taken("m2");
        assert_eq!(kept(&b), Some(vec!["m2".parse().unwrap()]));
        b.answered("two");
        assert_eq!(kept(&b), Some(Vec::new()), "it has run");
    }

    #[test]
    fn a_line_saved_with_no_time_to_give_up_is_let_go_at_once() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.tracker.interrupt(
            Address::Person("ada".into()),
            None,
            Some(("int".into(), 10_000)),
        );
        let mut legacy = serde_json::to_value(&b.tracker).unwrap();
        legacy.as_object_mut().unwrap().remove("expires");
        b.tracker = serde_json::from_value(legacy).unwrap();
        b.offer("m2");
        assert_eq!(b.due(0), ["start m2 intro"]);
    }

    #[test]
    fn an_interrupt_the_harness_refuses_ends_nothing_and_holds_nothing() {
        let ada = Address::Person("ada".into());
        let mut b = Bench::new(vec![plain(1), from(2, "chief", true)]);
        b.open("m1");
        b.tracker
            .interrupt(ada, Some(120_000), Some(("int".into(), 10_000)));
        assert!(!b.tracker.answered("another", false, true), "not its line");
        assert!(b.tracker.answered("int", true, true));
        assert_eq!(b.tracker.interrupting(), None);
        assert_eq!(b.tracker.hold(), None);
        // The turn goes on, and takes slips again.
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
    }

    #[test]
    fn a_slip_asked_again_is_never_untaken() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(
            b.tracker.untaken(),
            ["m2"].map(|id| id.parse::<MessageId>().unwrap())
        );
        assert_eq!(b.due(0), ["slip m2"]);
        assert_eq!(
            b.tracker.untaken(),
            ["m2"].map(|id| id.parse::<MessageId>().unwrap()),
            "written, not yet taken"
        );
        b.taken("m2");
        assert!(b.tracker.untaken().is_empty());
        // The turn ends with m2 unanswered: it waits again, and is written again, never as not yet seen.
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert!(b.tracker.untaken().is_empty());
        assert_eq!(b.due(0), ["again m2"]);
        assert!(b.tracker.untaken().is_empty(), "written again");
    }

    #[test]
    fn a_turn_that_ends_well_was_not_interrupted() {
        let mut b = Bench::new(vec![plain(1), from(2, "chief", false), plain(3)]);
        b.open("m1");
        b.tracker
            .interrupt(Address::Person("ada".into()), Some(9_000), None);
        assert_eq!(b.answered("all done"), ["answer m1: all done"]);
        // Ada still speaks next.
        b.offer("m2");
        assert_eq!(b.due(0), NOTHING);
        b.offer("m3");
        assert_eq!(b.due(0), ["start m3"]);
    }

    #[test]
    fn a_hold_ends_after_its_time_and_an_agents_interrupt_holds_nothing() {
        let mut b = Bench::new(vec![plain(1), blocker(2), from(3, "chief", false)]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        b.tracker
            .interrupt(Address::Person("ada".into()), Some(5_000), None);
        b.aborted();
        b.offer("m3");
        assert_eq!(b.due(4_999), NOTHING);
        assert_eq!(b.due(5_000), ["again m2"]);
        assert_eq!(b.tracker.hold(), None);

        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        b.offer("m2");
        b.tracker
            .interrupt(Address::Agent("chief".into()), None, None);
        assert_eq!(b.due(0), NOTHING, "the turn is still ending");
        assert_eq!(
            b.aborted(),
            ["answer m1:  (error: aborted) (interrupted by chief)"]
        );
        assert_eq!(b.due(0), ["start m2"]);

        // A manage agent's interrupt after a person's keeps the person's hold and name.
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        b.offer("m2");
        b.tracker
            .interrupt(Address::Person("ada".into()), Some(5_000), None);
        b.tracker
            .interrupt(Address::Agent("chief".into()), None, None);
        assert_eq!(
            b.aborted(),
            ["answer m1:  (error: aborted) (interrupted by @ada)"]
        );
        assert_eq!(b.due(4_999), NOTHING);
        assert_eq!(b.due(5_000), ["start m2"]);
    }

    #[test]
    fn an_interrupt_and_its_hold_survive_a_restart() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        b.tracker
            .interrupt(Address::Person("ada".into()), Some(9_000), None);
        let saved = serde_json::to_string(&b.tracker).unwrap();
        b.tracker = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            b.aborted(),
            ["answer m1:  (error: aborted) (interrupted by @ada)"]
        );
        b.offer("m2");
        assert_eq!(
            b.due(0),
            ["start m2"],
            "Ada's own message after the interrupt"
        );
    }

    #[test]
    fn refused_twice_is_retried_and_the_third_time_dropped() {
        let mut b = Bench::new(vec![plain(1), plain(2), plain(3)]);
        b.open("m1");
        b.answered("one");
        b.offer("m2");
        b.offer("m3");

        assert_eq!(b.due(0), ["start m2"]);
        let first = b.markers["m2"].clone();
        assert_eq!(b.refused("m2", "busy"), NOTHING);
        assert!(!b.tracker.busy());
        assert_eq!(b.due(0), ["start m2"], "back at the front, ahead of m3");
        let second = b.markers["m2"].clone();
        assert_ne!(first, second, "a marker is new for every write");
        assert_eq!(b.refused("m2", "busy"), NOTHING);
        assert_eq!(b.due(0), ["start m2"]);
        assert_eq!(b.refused("m2", "still busy"), ["drop m2: still busy"]);
        assert_eq!(b.due(0), ["start m3"]);
    }

    #[test]
    fn refusals_are_counted_from_the_last_time_the_line_was_taken() {
        let mut b = Bench::new(vec![plain(1), blocker(2)]);
        b.open("m1");
        b.offer("m2");
        for _ in 0..2 {
            assert_eq!(b.due(0), ["slip m2"]);
            assert_eq!(b.refused("m2", "busy"), NOTHING);
        }
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        assert_eq!(b.answered("one"), ["answer m1: one"]);

        for _ in 0..2 {
            assert_eq!(b.due(0), ["again m2"], "asked again, not started afresh");
            assert_eq!(b.refused("m2", "busy"), NOTHING);
        }
        assert_eq!(b.due(0), ["again m2"]);
        assert_eq!(b.refused("m2", "full"), ["drop m2: full"]);
    }

    #[test]
    fn a_refused_first_line_keeps_the_intro_on_its_retry() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.offer("m1");
        assert_eq!(b.due(0), ["start m1 intro"]);
        assert_eq!(b.refused("m1", "busy"), NOTHING);
        assert_eq!(
            b.due(0),
            ["start m1 intro"],
            "the agent never saw the first"
        );
        b.taken("m1");
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        b.offer("m2");
        assert_eq!(
            b.due(0),
            ["start m2"],
            "taken once, the intro is not repeated"
        );
    }

    #[test]
    fn a_slip_answered_before_its_own_turn_is_not_asked_again() {
        let mut b = Bench::new(vec![plain(1), blocker(2), blocker(3), plain(4)]);
        b.open("m1");
        for id in ["m2", "m3", "m4"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["slip m2", "slip m3"]);
        b.taken("m2");
        b.taken("m3");
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert_eq!(b.due(0), ["again m2"]);
        b.taken("m2");
        // During m2's turn the agent answers m3 with `atm send --reply-to`.
        b.world.answered.insert("m3".parse().unwrap());
        assert_eq!(b.answered("two"), ["answer m2: two"]);
        assert_eq!(b.due(0), ["start m4"], "no turn is spent on m3");
    }

    #[test]
    fn resume_rewrites_only_what_was_not_received() {
        let mut b = Bench::new(vec![plain(1), blocker(2), blocker(3)]);
        b.offer("m1");
        assert_eq!(b.due(0), ["start m1 intro"]);
        assert_eq!(
            b.tracker.resume(),
            [Action::Write {
                marker: "00000001-0000-4000-8000-000000000001".into(),
                id: "m1".parse().unwrap(),
                how: How::Start,
                intro: true,
            }]
        );

        b.taken("m1");
        b.offer("m2");
        b.offer("m3");
        assert_eq!(b.due(0), ["slip m2", "slip m3"]);
        b.received("m2");
        assert_eq!(
            b.tracker.resume(),
            [Action::Write {
                marker: "00000003-0000-4000-8000-000000000003".into(),
                id: "m3".parse().unwrap(),
                how: How::Slip,
                intro: false,
            }]
        );
    }

    #[test]
    fn owed_lists_each_id_once() {
        let mut b = Bench::new(vec![
            plain(1),
            blocker(2),
            blocker(3),
            plain(4),
            final_text(5),
            plain(6),
        ]);
        b.open("m1");
        b.offer("m2");
        assert_eq!(b.due(0), ["slip m2"]);
        b.taken("m2");
        b.offer("m3");
        assert_eq!(b.due(0), ["slip m3"]);
        for id in ["m4", "m5", "m6"] {
            b.offer(id);
        }
        b.world.answered.insert("m6".parse().unwrap());
        // Waiting m4 (m5 is a final text, m6 is answered), written m3, the turn's starter m1 and its slip m2.
        assert_eq!(
            b.tracker.owed(&b.world),
            ["m4", "m3", "m1", "m2"].map(|id| id.parse::<MessageId>().unwrap())
        );

        let everywhere: Tracker = serde_json::from_value(json!({
            "waiting": [{"id": "m1", "again": true}],
            "written": [{"marker": "x", "id": "m1", "how": "Slip", "intro": false, "received": true}],
            "turn": {"starter": "m1", "slipped": ["m1", "m4"]},
            "quiet_until": null,
            "introduced": true,
            "seq": 2,
            "mark": 6,
            "refused": {},
        }))
        .unwrap();
        assert_eq!(
            everywhere.owed(&b.world),
            ["m1", "m4"].map(|id| id.parse::<MessageId>().unwrap())
        );
    }

    #[test]
    fn offer_and_skip_respect_the_mark() {
        let mut b = Bench::new(vec![plain(3), plain(5), plain(7), plain(8)]);
        b.tracker = Tracker::fresh(5);
        assert_eq!(b.tracker.mark(), 5);
        b.offer("m3");
        b.offer("m5");
        assert_eq!(b.tracker.mark(), 5);
        assert_eq!(b.due(0), NOTHING);

        b.offer("m7");
        assert_eq!(b.tracker.mark(), 7);
        b.tracker.skip(9);
        assert_eq!(b.tracker.mark(), 9);
        b.tracker.skip(4);
        assert_eq!(b.tracker.mark(), 9);
        b.offer("m8");
        b.offer("m7");

        assert_eq!(b.due(0), ["start m7 intro"]);
        b.taken("m7");
        assert_eq!(b.answered("seven"), ["answer m7: seven"]);
        assert_eq!(b.due(0), NOTHING);
    }

    #[test]
    fn a_skipped_message_can_be_restored() {
        let mut b = Bench::new(vec![final_text(3), plain(4)]);
        b.tracker.skip(3);
        b.open("m4");
        // The mark is past m3, so offering it again does nothing.
        b.offer("m3");
        let skipped = b.world.message(&"m3".parse().unwrap()).unwrap();
        b.tracker.restore(&skipped);
        assert_eq!(b.tracker.mark(), 4);
        assert_eq!(b.answered("four"), ["answer m4: four"]);
        assert_eq!(b.due(0), ["start m3"]);
        b.taken("m3");
        assert_eq!(b.answered("read"), NOTHING);
        assert_eq!(b.due(0), NOTHING);
    }

    #[test]
    fn unknown_markers_and_stray_answers_are_ignored() {
        let mut b = Bench::new(vec![plain(1)]);
        assert_eq!(b.answered("nobody asked"), NOTHING);
        b.offer("m1");
        assert_eq!(b.due(0), ["start m1 intro"]);

        let marker = String::from("ffffffff-0000-4000-8000-000000000001");
        assert_eq!(
            b.event(Event::Received {
                marker: marker.clone()
            }),
            NOTHING
        );
        assert_eq!(
            b.event(Event::Taken {
                marker: marker.clone()
            }),
            NOTHING
        );
        assert_eq!(
            b.event(Event::Refused {
                marker,
                why: "no".into()
            }),
            NOTHING
        );
        assert_eq!(
            b.answered("still nobody"),
            NOTHING,
            "a stray Taken opened no turn"
        );
        assert_eq!(b.due(0), NOTHING, "a stray Refused put nothing back");

        b.taken("m1");
        assert_eq!(b.answered("one"), ["answer m1: one"]);
    }

    #[test]
    fn an_id_the_store_does_not_know_is_dropped() {
        let mut b = Bench::new(vec![plain(1), plain(3)]);
        b.offer("m1");
        b.tracker.offer(&blocker(2));
        b.offer("m3");
        assert_eq!(
            b.due(0),
            ["start m1 intro"],
            "the unknown blocker is not written"
        );
        b.taken("m1");
        b.world.messages.remove(0);
        assert_eq!(
            b.tracker.owed(&b.world),
            ["m3"].map(|id| id.parse::<MessageId>().unwrap())
        );
        assert_eq!(b.answered("one"), NOTHING, "nobody to answer");
        assert_eq!(b.due(0), ["start m3"]);

        for _ in 0..2 {
            assert_eq!(b.refused("m3", "busy"), NOTHING);
            assert_eq!(b.due(0), ["start m3"]);
        }
        b.world.messages.clear();
        assert_eq!(b.refused("m3", "busy"), NOTHING, "nobody to tell");
        assert_eq!(b.due(0), NOTHING);
        assert!(!b.tracker.busy());
    }

    #[test]
    fn state_round_trips_through_json() {
        let mut b = Bench::new(vec![
            plain(1),
            blocker(2),
            blocker(3),
            blocker(4),
            plain(5),
            blocker(6),
        ]);
        b.open("m1");
        for id in ["m2", "m3", "m4", "m5", "m6"] {
            b.offer(id);
        }
        assert_eq!(b.due(0), ["slip m2", "slip m3", "slip m4", "slip m6"]);
        b.taken("m2");
        b.received("m3");
        assert_eq!(b.refused("m6", "busy"), NOTHING);
        b.tracker.quiet(Some(9_000));

        let saved = serde_json::to_string(&b.tracker).unwrap();
        b.tracker = serde_json::from_str(&saved).unwrap();
        assert_eq!(serde_json::to_string(&b.tracker).unwrap(), saved);

        // The mark, what is written and whether it was received.
        assert_eq!(b.tracker.mark(), 6);
        assert!(b.tracker.busy());
        assert_eq!(
            b.tracker.resume(),
            [Action::Write {
                marker: "00000004-0000-4000-8000-000000000004".into(),
                id: "m4".parse().unwrap(),
                how: How::Slip,
                intro: false,
            }]
        );
        // Quiet, the waiting list and its order, and m6's one refusal.
        assert_eq!(b.due(8_999), NOTHING);
        assert_eq!(b.due(9_000), ["slip m6"]);
        assert_eq!(b.refused("m6", "busy"), NOTHING);
        assert_eq!(b.due(9_000), ["slip m6"]);
        assert_eq!(b.refused("m6", "full"), ["drop m6: full"]);
        // The open turn, its slips, the intro already given and the marker counter.
        b.taken("m3");
        b.taken("m4");
        assert_eq!(b.answered("one"), ["answer m1: one"]);
        assert_eq!(b.due(9_000), ["again m2"]);
        assert_eq!(b.markers["m2"], "00000008-0000-4000-8000-000000000002");
        b.taken("m2");
        assert_eq!(b.answered("two"), ["answer m2: two"]);
        assert_eq!(b.due(9_000), ["again m3"]);
        b.taken("m3");
        b.answered("three");
        assert_eq!(b.due(9_000), ["again m4"]);
        b.taken("m4");
        b.answered("four");
        assert_eq!(b.due(9_000), ["start m5"]);
    }

    #[test]
    fn refused_manager_interrupt_clears_hold_installed_by_joining_person() {
        let mut b = Bench::new(vec![plain(1), plain(2)]);
        b.open("m1");
        b.offer("m2");
        let chief = Address::Agent("chief".into());
        let person = Address::Person("ada".into());
        b.tracker
            .interrupt(chief.clone(), None, Some(("int-1".into(), 10_000)));
        b.tracker.interrupt(person, Some(120_000), None);
        assert!(b.tracker.hold().is_some());
        assert!(b.tracker.answered("int-1", true, true));
        assert!(b.tracker.hold().is_none());
        assert!(b.tracker.interrupting().is_none());
    }
}
