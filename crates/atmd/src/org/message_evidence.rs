//! Exact receipts and receive-order activity, never a prompt transcript.
//!
//! Only already-translated neutral lifecycle events enter here. The connection
//! tap must first apply the translated event, exclude child contexts, and prove
//! original parent/session/pane eligibility. Registry Ok alone is not that
//! proof. In particular, never repair an old event with a new pane occupant's
//! identity. Accepted status-line activity is activity only; a poll is not
//! activity. Activity/token visibility may latch probably-landed, never a
//! receipt.
//!
//! A parent event whose proof is missing (the apply failed, the registry
//! stalled or closed, the row is absent or ambiguous) is never dropped. It
//! enters as unproven and reaches exactly the scopes the proven event would
//! have reached, judged by the event's own identity. There it can only hold:
//! it latches probably-landed, and never binds a lazy scope or confirms. So a
//! lost proof holds the messages that event could affect, until a new arm or
//! the owner's retry, and leaves every other message alone.
//!
//! Two facts hold a message whatever else fails to match, and neither can
//! confirm. An event of the attempted (bound) session holds its latest scope
//! on whatever pane its hook reports. And an event whose prompt is a
//! message's exact reference, when it confirms nothing, holds that message
//! from any session, pane or harness: only the paste produces that text.
//!
//! Register/arm/observe share one short synchronous lock. Coalesced wakeups do
//! not discard retained facts. No await or callback into the service on
//! ingestion. Keep earlier attempt scopes for late receipts, including after
//! final failure.
//!
//! Failures stay with their cause. A bad or unstorable register/arm is refused
//! to its caller, and no input may follow it. Only a broken internal invariant
//! (a poisoned lock, a clock outside its range, an Activity that history could
//! not retain) disables evidence for everyone, which blocks input and retries.
//!
//! Known limit: nothing evicts a finally failed message that was attempted,
//! since a late receipt may still confirm it. Such a message keeps its
//! reference and its scopes; one that failed without a scope keeps nothing.
//! After 4096 attempted-and-failed messages in one log, new messages to agents
//! are refused ("message evidence reference capacity exhausted") until the log
//! is replaced. A restart does not clear it: each start expects the last
//! attempt of every such message again, where its scope can be rebuilt.
//! Retained receipts keep working.
//!
//! Lock order: evidence, then history. The tap stamps an event's receive time
//! and forwards its Activity to history under one evidence lock acquisition, so
//! each event keeps its own time and nothing is retained per session. History
//! never calls evidence.
//!
//! Wakes are a `watch` counter, moved when a fact changes: every consumer (A2's scheduler, B's confirmation
//! wait) holds its own receiver from `subscribe`, so none misses a change.

use super::message_history::{HistoryUpdate, MessageHistoryHandle, RecoveryGuard};
use super::messages::{MessageClock, MessageError};
use crate::control::reservation::PaneId;
use atm_core::{Harness, LifecycleEvent, SessionId};
use atm_org::{AgentId, DeliveryReceipt, MessageId};
use chrono::{DateTime, Utc};
use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard, Weak},
};
use tokio::sync::watch;

/// Scope recorded after Attempted is applied, before paste can be dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptScope {
    pub message_id: MessageId,
    /// Org log sequence of the applied DeliveryAttempted, not the attempt number.
    pub attempt_seq: u64,
    pub recipient: AgentId,
    pub pane: PaneId,
    pub harness: Harness,
    /// Some requires this exact session and pane, not a later binding.
    pub session_id: Option<SessionId>,
    /// A lazy first prompt needs an eligible parent outside this baseline on the
    /// same owned pane/harness. The tap is responsible for parent eligibility.
    /// Child/pending IDs never confirm.
    pub excluded_sessions: HashSet<SessionId>,
}

/// Small retained facts, not a transcript or a status-derived receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptEvidence {
    pub receipt: Option<DeliveryReceipt>,
    pub probably_landed: bool,
}

/// Sole owner of one claimed recovery. Predicate clones cannot keep it alive.
#[derive(Debug)]
pub(super) struct RecoveryClaim {
    scope: AttemptScope,
    guard: RecoveryGuard,
    evidence: MessageEvidence,
    history: MessageHistoryHandle,
}

impl RecoveryClaim {
    pub(super) fn scope(&self) -> &AttemptScope {
        &self.scope
    }
    pub(super) fn guard(&self) -> RecoveryGuard {
        self.guard.clone()
    }
}

impl Drop for RecoveryClaim {
    fn drop(&mut self) {
        self.guard.revoke();
        self.evidence
            .deregister_recovery(self.scope.message_id, &self.guard);
        self.history
            .deregister_recovery(self.scope.message_id, &self.guard);
    }
}

/// References: one for each open message, and one for each finally failed
/// message that still has a scope. The second kind is never evicted, so it
/// bounds the attempted-and-failed messages of one log (see the module docs).
pub(super) const MAX_MESSAGES: usize = 4096;
/// Scopes over all references. A full store refuses the next arm, and with it
/// the attempt; it empties only as receipts are acknowledged.
const MAX_SCOPES: usize = 16384;
/// Bounds one scope's excluded baseline, not the sessions the daemon sees.
const MAX_SESSIONS: usize = 4096;

#[derive(Debug)]
struct Scope {
    identity: AttemptScope,
    /// Freeze the first eligible lazy-session observation before pane reuse.
    lazy_session: Option<SessionId>,
}
#[derive(Debug)]
struct Entry {
    recovery_guard: Option<Weak<AtomicBool>>,
    expected: String,
    scopes: Vec<Scope>,
    receipt: Option<DeliveryReceipt>,
    probably_landed: bool,
    /// The owner released the latest attempt's latch: until a new arm, that
    /// attempt's session activity no longer sets it.
    released: bool,
}

#[derive(Debug, Default)]
struct State {
    disabled: Option<String>,
    messages: HashMap<MessageId, Entry>,
    scopes: usize,
}

/// Build once per daemon and clone to share retention and the clock origin.
#[derive(Debug, Clone)]
pub struct MessageEvidence {
    clock: MessageClock,
    state: Arc<Mutex<State>>,
    wake: watch::Sender<u64>,
}

impl MessageEvidence {
    #[must_use]
    pub fn new(clock: MessageClock) -> Self {
        Self {
            clock,
            state: Arc::new(Mutex::new(State::default())),
            wake: watch::Sender::new(0),
        }
    }

    #[must_use]
    pub fn disabled(clock: MessageClock, reason: impl Into<String>) -> Self {
        Self {
            clock,
            state: Arc::new(Mutex::new(State {
                disabled: Some(reason.into()),
                ..State::default()
            })),
            wake: watch::Sender::new(0),
        }
    }

    #[must_use]
    pub fn clock(&self) -> &MessageClock {
        &self.clock
    }

    fn state(&self) -> Result<MutexGuard<'_, State>, MessageError> {
        let state = self.state.lock().map_err(|poisoned| {
            for entry in poisoned.into_inner().messages.values() {
                RecoveryGuard::revoke_registration(&entry.recovery_guard);
            }
            MessageError::Unavailable("message evidence lock poisoned".into())
        })?;
        if let Some(reason) = &state.disabled {
            return Err(MessageError::Unavailable(reason.clone()));
        }
        Ok(state)
    }

    /// One wake per consumer for every changed fact (a latch, a receipt, an
    /// arm, a disable), not for every event; see the module docs.
    #[must_use]
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    fn wake(&self) {
        self.wake
            .send_modify(|changes| *changes = changes.wrapping_add(1));
    }

    /// Cheap check for the tap: a disabled store needs no registry proof.
    pub(crate) fn available(&self) -> bool {
        self.state().is_ok()
    }

    /// Only for a broken internal invariant, never for one caller or event.
    /// Reached at most once: `state` refuses a disabled store.
    fn disable(&self, state: &mut State, reason: &str) -> MessageError {
        tracing::error!(reason, "Message evidence disabled until restart");
        for entry in state.messages.values() {
            RecoveryGuard::revoke_registration(&entry.recovery_guard);
        }
        state.disabled = Some(reason.into());
        self.wake();
        MessageError::Unavailable(reason.into())
    }

    /// B registers the full exact inbox reference (or a start line's own
    /// text) before any attempt, not a token substring, body, first_prompt
    /// preview, prompt_id or turn_id.
    /// A wrong text or a full store refuses this caller only: nothing is stored
    /// or evicted, and no input may follow a failed registration.
    pub fn register(&self, id: MessageId, expected_prompt: String) -> Result<(), MessageError> {
        let mut state = self.state()?;
        if expected_prompt != super::message_delivery::inbox_reference(id)
            && expected_prompt != super::start_line::start_reference(id)
            && expected_prompt != super::start_line::resume_reference(id)
        {
            return Err(MessageError::Refused(
                "message reference does not match its ID".into(),
            ));
        }
        if state.messages.contains_key(&id) {
            return Ok(());
        }
        if state.messages.len() >= MAX_MESSAGES {
            return Err(MessageError::Unavailable(
                "message evidence reference capacity exhausted".into(),
            ));
        }
        state.messages.insert(
            id,
            Entry {
                recovery_guard: None,
                expected: expected_prompt,
                scopes: Vec::new(),
                receipt: None,
                probably_landed: false,
                released: false,
            },
        );
        Ok(())
    }

    /// Sealed integration observation: log only the stored guarded reference,
    /// never the note body or a claim about a pane attempt.
    #[cfg(debug_assertions)]
    pub(super) fn trace_peer_wake(
        &self,
        id: MessageId,
        recipient: &atm_org::AgentId,
        origin: &atm_org::PeerOrigin,
    ) {
        if !tracing::enabled!(tracing::Level::TRACE) {
            return;
        }
        let reference = self
            .state()
            .ok()
            .and_then(|state| state.messages.get(&id).map(|entry| entry.expected.clone()));
        if let Some(reference) = reference {
            tracing::trace!(message_id = %id, %recipient, origin_host = %origin.host,
                origin_id = origin.id, ?reference, "Guarded peer wake");
        }
    }

    /// A stale, inconsistent or ineligible scope, or a full store, refuses this
    /// caller only and leaves every retained scope, latch and receipt as it was.
    pub fn arm(&self, scope: AttemptScope) -> Result<(), MessageError> {
        let mut state = self.state()?;
        let entry = state
            .messages
            .get(&scope.message_id)
            .ok_or_else(|| MessageError::Unavailable("message reference not registered".into()))?;
        if let Some(last) = entry.scopes.last() {
            if last.identity == scope {
                return Ok(());
            }
            if scope.attempt_seq <= last.identity.attempt_seq
                || scope.recipient != last.identity.recipient
            {
                return Err(MessageError::Refused(
                    "message attempt scope is inconsistent".into(),
                ));
            }
        }
        if scope.attempt_seq == 0
            || scope
                .session_id
                .as_ref()
                .is_some_and(|id| id.is_pending() || scope.excluded_sessions.contains(id))
        {
            return Err(MessageError::Refused(
                "message attempt scope is ineligible".into(),
            ));
        }
        if state.scopes >= MAX_SCOPES || scope.excluded_sessions.len() > MAX_SESSIONS {
            return Err(MessageError::Unavailable(
                "message evidence scope capacity exhausted".into(),
            ));
        }
        if let Some(entry) = state.messages.get_mut(&scope.message_id) {
            RecoveryGuard::revoke_registration(&entry.recovery_guard);
            entry.scopes.push(Scope {
                identity: scope,
                lazy_session: None,
            });
            entry.probably_landed = false;
            entry.released = false;
            state.scopes += 1;
        }
        self.wake();
        Ok(())
    }

    /// The owner's retry of the latest attempt, accepting the duplicate risk.
    /// Clears the latch, and that attempt's session activity no longer sets
    /// it: otherwise the next evidence copy would undo the retry. Scopes and
    /// a receipt stay, so a late receipt still confirms, and the message's
    /// exact reference still holds it. A newer armed attempt refuses the
    /// release as stale; an attempt that was never armed here (it predates
    /// this process, or its arm failed) has no scope to compare with.
    pub(crate) fn release(&self, id: MessageId, attempt_seq: u64) -> Result<(), MessageError> {
        let mut state = self.state()?;
        let entry = state
            .messages
            .get_mut(&id)
            .ok_or_else(|| MessageError::Unavailable("message reference not registered".into()))?;
        if (entry.scopes.last()).is_some_and(|scope| scope.identity.attempt_seq > attempt_seq) {
            return Err(MessageError::Conflict(
                "message attempt sequence does not match".into(),
            ));
        }
        RecoveryGuard::revoke_registration(&entry.recovery_guard);
        let changed = entry.probably_landed;
        entry.probably_landed = false;
        entry.released = true;
        if changed {
            self.wake();
        }
        Ok(())
    }

    /// Every retained receipt nobody has acknowledged yet: what the scheduler
    /// still has to persist as Delivered, for a finally failed message too.
    pub(crate) fn confirmed(&self) -> Result<Vec<(MessageId, DeliveryReceipt)>, MessageError> {
        let state = self.state()?;
        Ok((state.messages.iter())
            .filter_map(|(id, entry)| Some((*id, entry.receipt.clone()?)))
            .collect())
    }

    /// Claim under evidence→history locks, so receiving a veto cannot slip
    /// between checking eligibility and registering its revocable guard.
    pub(super) fn claim_recovery(
        &self,
        history: &MessageHistoryHandle,
        scope: AttemptScope,
        cancelled: bool,
        now: DateTime<Utc>,
    ) -> Result<RecoveryClaim, MessageError> {
        let mut state = self.state()?;
        let entry = state
            .messages
            .get_mut(&scope.message_id)
            .ok_or_else(|| MessageError::Unavailable("message reference not registered".into()))?;
        if entry
            .scopes
            .last()
            .is_none_or(|last| last.identity != scope)
        {
            return Err(MessageError::Conflict(
                "recovery evidence scope changed".into(),
            ));
        }
        history.record(
            HistoryUpdate::Evidence {
                id: scope.message_id,
                receipt: entry.receipt.clone(),
                probably_landed: entry.probably_landed,
            },
            now,
        )?;
        let guard =
            history.claim_recovery(scope.clone(), entry.receipt.is_some(), cancelled, now)?;
        entry.recovery_guard = Some(guard.registration());
        Ok(RecoveryClaim {
            scope,
            guard,
            evidence: self.clone(),
            history: history.clone(),
        })
    }

    fn deregister_recovery(&self, id: MessageId, guard: &RecoveryGuard) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = state.messages.get_mut(&id) {
            RecoveryGuard::deregister(&mut entry.recovery_guard, guard);
        }
    }

    #[cfg(test)]
    pub(super) fn recovery_registrations(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .messages
            .values()
            .filter(|entry| entry.recovery_guard.is_some())
            .count()
    }

    /// An unknown or acknowledged ID is unavailable, as in `snapshot`: Ok(None)
    /// could incorrectly authorize an automatic retry.
    pub fn receipt(&self, id: MessageId) -> Result<Option<DeliveryReceipt>, MessageError> {
        self.snapshot(id).map(|facts| facts.receipt)
    }

    pub fn snapshot(&self, id: MessageId) -> Result<AttemptEvidence, MessageError> {
        let state = self.state()?;
        let entry = state
            .messages
            .get(&id)
            .ok_or_else(|| MessageError::Unavailable("message reference not registered".into()))?;
        Ok(AttemptEvidence {
            receipt: entry.receipt.clone(),
            probably_landed: entry.probably_landed,
        })
    }

    /// Call only after Delivered is committed and history.folded has completed.
    /// Failed append/reply loss must leave the receipt and scopes retained.
    pub fn acknowledge(
        &self,
        id: MessageId,
        receipt: &DeliveryReceipt,
    ) -> Result<(), MessageError> {
        let mut state = self.state()?;
        if let Some(entry) = state.messages.get(&id) {
            if entry.receipt.as_ref() != Some(receipt) {
                return Err(MessageError::Conflict(
                    "message receipt does not match retained evidence".into(),
                ));
            }
            RecoveryGuard::revoke_registration(&entry.recovery_guard);
            state.scopes = state.scopes.saturating_sub(entry.scopes.len());
            state.messages.remove(&id);
        }
        Ok(())
    }

    /// A message that failed for good and has no scope can never be confirmed,
    /// so its reference buys nothing: forget it. With a scope it stays, for a
    /// late receipt.
    pub(crate) fn forget_unscoped(&self, id: MessageId) {
        if let Ok(mut state) = self.state() {
            if (state.messages.get(&id)).is_some_and(|entry| entry.scopes.is_empty()) {
                if let Some(entry) = state.messages.get(&id) {
                    RecoveryGuard::revoke_registration(&entry.recovery_guard);
                }
                state.messages.remove(&id);
            }
        }
    }

    /// Only the tap's accepted original parent identity may enter here.
    pub fn observe(
        &self,
        session: &SessionId,
        pane: Option<&str>,
        harness: Harness,
        event: &LifecycleEvent,
    ) -> Result<(), MessageError> {
        self.credit(session, pane, Some(harness), prompt(event), true, None)
    }

    /// The connection tap's entry. A status line has no event and no harness.
    /// Stamps the receive time, credits the scopes and forwards the Activity
    /// to history under one lock acquisition; never substitute a later time.
    /// `proven` is the tap's parent proof; see the module docs for an event
    /// without it. Either way the receive fact is real activity for history.
    pub(crate) fn tap(
        &self,
        session: &SessionId,
        pane: Option<&str>,
        harness: Option<Harness>,
        event: Option<&LifecycleEvent>,
        proven: bool,
        history: Option<&MessageHistoryHandle>,
    ) -> Result<(), MessageError> {
        self.credit(
            session,
            pane,
            harness,
            event.and_then(prompt),
            proven,
            history,
        )
    }

    /// Genuine accepted status-line activity cannot create a receipt or bind a
    /// lazy scope (it lacks that scope's positive harness identity).
    pub fn observe_activity(
        &self,
        session: &SessionId,
        pane: Option<&str>,
    ) -> Result<(), MessageError> {
        self.credit(session, pane, None, None, true, None)
    }

    fn credit(
        &self,
        session: &SessionId,
        pane: Option<&str>,
        harness: Option<Harness>,
        prompt: Option<&str>,
        proven: bool,
        history: Option<&MessageHistoryHandle>,
    ) -> Result<(), MessageError> {
        let mut state = self.state()?;
        let pane = pane.map(PaneId::parse).transpose()?;
        let at = self
            .clock
            .now()
            .map_err(|_| self.disable(&mut state, "message evidence clock unavailable"))?;
        // A pending ID is no session: it is never bound and is no activity.
        let pending = session.is_pending();
        let mut changed = false;
        for entry in state.messages.values_mut() {
            let before = (entry.probably_landed, entry.receipt.is_some());
            let named = prompt == Some(entry.expected.as_str());
            let last_seq = entry.scopes.last().map(|s| s.identity.attempt_seq);
            for scope in entry.scopes.iter_mut().filter(|_| !pending) {
                let identity = &scope.identity;
                if harness.is_some_and(|h| h != identity.harness) {
                    continue;
                }
                let on_pane = pane.as_ref().is_none_or(|p| p == &identity.pane);
                let latest = Some(identity.attempt_seq) == last_seq;
                let bound = identity.session_id.as_ref().or(scope.lazy_session.as_ref());
                // Whether this scope may bind or confirm from the event. A
                // proof is about the pane the event names, never another one.
                let mut trusted = proven && on_pane;
                if let Some(bound) = bound {
                    // The attempted session's own event counts whatever pane
                    // its hook reports: a hook can name its forwarder's pane.
                    if bound != session {
                        continue;
                    }
                } else {
                    if !on_pane
                        || pane.is_none()
                        || harness.is_none()
                        || identity.excluded_sessions.contains(session)
                    {
                        continue;
                    }
                    // Only the latest scope binds lazily. Once a newer attempt
                    // is armed, an unbound scope can no longer tell its session
                    // from a later occupant of a reused pane.
                    trusted = proven && latest;
                    if trusted {
                        scope.lazy_session = Some(session.clone());
                    }
                }
                if latest && !entry.released {
                    entry.probably_landed = true;
                }
                if trusted && named && pane.is_some() && entry.receipt.is_none() {
                    entry.receipt = Some(DeliveryReceipt {
                        session_id: session.clone(),
                        confirmation: "prompt_submit_exact_reference".into(),
                    });
                }
            }
            // The text names the message, and nothing but its paste produces
            // it. When no scope could confirm from it, it may be a lost late
            // receipt or the paste submitted elsewhere: hold the message, from
            // whatever session, pane or harness, rather than lose the fact.
            // A message that was never attempted has no paste to have landed.
            if named && entry.receipt.is_none() && !entry.scopes.is_empty() {
                entry.probably_landed = true;
            }
            if entry.probably_landed || entry.receipt.is_some() {
                RecoveryGuard::revoke_registration(&entry.recovery_guard);
            }
            changed |= before != (entry.probably_landed, entry.receipt.is_some());
        }
        if changed {
            self.wake();
        }
        if pending {
            return Ok(());
        }
        if let Some(history) = history {
            let update = HistoryUpdate::Activity {
                at,
                session_id: session.clone(),
                pane,
            };
            if history.record(update, at).is_err() {
                return Err(self.disable(&mut state, "message activity history unavailable"));
            }
        }
        Ok(())
    }
}

fn prompt(event: &LifecycleEvent) -> Option<&str> {
    match event {
        LifecycleEvent::PromptSubmit { prompt } => prompt.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
#[path = "message_evidence_tests.rs"]
mod tests;
