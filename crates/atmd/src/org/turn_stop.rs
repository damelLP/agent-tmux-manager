//! One note to a seat's manager when the seat's turn dies on a provider error.
//!
//! The seat goes idle like after any turn, so without the note nobody learns
//! that it stopped short. A harness settles once per run, after its own
//! retries; repeats come only from new prompts, such as queued messages
//! delivered to a seat at its usage limit. One ordered worker per harness
//! connection therefore notes the first error stop and stays quiet until a
//! clean stop.
//!
//! Known limits. The latch belongs to the connection, not to the seat, and
//! lives in memory: after a harness reconnect or a daemon restart, a seat
//! that is still failing gets one more note. An error stop that finds the
//! worker's queue full is dropped; a clean stop never is.

use super::{agent_context::manager_address, reporting_line::outcome_manager, OrgHandle};
use atm_core::SessionId;
use atm_org::{Address, Agent, MessageContent, MessageKind, OrgCommand, OrgState};
use chrono::{DateTime, Utc};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::{CancellationToken, DropGuard};

/// A run of `session` on `pane` whose last reply died on a provider error of
/// `class`, proven at the connection: stop number `seq` of that connection.
struct ErrorStop {
    session: SessionId,
    pane: String,
    class: &'static str,
    at: DateTime<Utc>,
    seq: u64,
}

/// One harness connection's hand on its worker. Dropping it stops the worker.
pub(crate) struct TurnStops {
    errors: mpsc::Sender<ErrorStop>,
    /// Number of the latest clean stop. A slot beside the queue, so the end of
    /// an episode never needs queue room.
    clean: Arc<AtomicU64>,
    seq: u64,
    _connection: DropGuard,
}

impl TurnStops {
    /// Reports a settled run of `session` on `pane`: the error class its last
    /// reply died on, or `None` for a reply that finished. Never waits.
    pub(crate) fn observe(
        &mut self,
        session: SessionId,
        pane: String,
        error: Option<&'static str>,
        at: DateTime<Utc>,
    ) {
        self.seq += 1;
        let seq = self.seq;
        let Some(class) = error else {
            self.clean.store(seq, Ordering::Release);
            return;
        };
        let stop = ErrorStop {
            session,
            pane,
            class,
            at,
            seq,
        };
        if let Err(error) = self.errors.try_send(stop) {
            tracing::warn!(%error, "Error stop observation lost");
        }
    }
}

/// The seat this pane's session is bound to. A clearing or down seat has no
/// bound session, so a late frame of the session it left names no seat.
fn bound_seat<'a>(state: &'a OrgState, stop: &ErrorStop) -> Option<&'a Agent> {
    state
        .agent_for_pane(&stop.pane)
        .filter(|seat| seat.session_id.as_ref() == Some(&stop.session))
}

/// Sends the note for `stop` to its seat's manager; whether it was sent.
/// Submits nothing once the connection is `gone`. A note submitted while the
/// connection was there stays: the actor keeps what it has accepted.
async fn note(
    org: &OrgHandle,
    stop: &ErrorStop,
    files: &Arc<Semaphore>,
    gone: &CancellationToken,
) -> bool {
    let Ok(state) = org.snapshot().await else {
        return false;
    };
    let Some(seat) = bound_seat(&state, stop) else {
        return false;
    };
    let fallback = manager_address(&seat.id, seat.role.as_ref()).unwrap_or(Address::Owner);
    let to = outcome_manager(&state, &seat.id, fallback, files.clone()).await;
    // The last wait is over and the submit below never waits. The worker's
    // own check comes only after this future was polled, so check here.
    if gone.is_cancelled() {
        return false;
    }
    let note = MessageContent {
        delivery_notice: None,
        from: Address::System,
        to,
        kind: MessageKind::Note,
        body: format!(
            "{}'s turn ended on a provider error ({}); the seat is idle and will not continue by itself.",
            seat.id, stop.class
        ),
        attachments: Vec::new(),
        task: None,
        post: None,
    };
    org.execute(OrgCommand::SendMessage(note), stop.at)
        .await
        .inspect_err(
            |error| tracing::warn!(agent = %seat.id, %error, "Provider-error note was not sent"),
        )
        .is_ok()
}

impl OrgHandle {
    /// Starts one harness connection's worker. It ends with the connection:
    /// once the returned handle is dropped it sends nothing new.
    pub(crate) fn turn_stops(&self) -> TurnStops {
        let (errors, mut queue) = mpsc::channel::<ErrorStop>(8);
        let (clean, gone) = (Arc::new(AtomicU64::new(0)), CancellationToken::new());
        let (org, last_clean, stop_worker) = (self.clone(), clean.clone(), gone.clone());
        tokio::spawn(async move {
            let files = Arc::new(Semaphore::new(1));
            // Number of the error stop last noted; 0 before the first note.
            let mut noted = 0;
            while let Some(stop) = queue.recv().await {
                let clean = last_clean.load(Ordering::Acquire);
                // Still the noted episode, or an error that a later clean stop
                // has already ended.
                if noted > clean || stop.seq < clean {
                    continue;
                }
                // Once the connection is gone, what is left in the queue sends nothing.
                let sent = gone.run_until_cancelled(note(&org, &stop, &files, &gone));
                if sent.await == Some(true) {
                    noted = stop.seq;
                }
            }
        });
        TurnStops {
            errors,
            clean,
            seq: 0,
            _connection: stop_worker.drop_guard(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Health, Request, TaskCommit};
    use super::*;
    use atm_org::{AgentId, OrgEvent};
    use std::time::Duration;
    use tokio::sync::{broadcast, watch};

    /// An organisation handle whose actor is the test: every request waits in
    /// the returned receiver until the test answers it.
    fn scripted() -> (OrgHandle, mpsc::Receiver<Request>, watch::Sender<Health>) {
        let (requests, actor) = mpsc::channel(64);
        let (alive, health) = watch::channel(Ok(0));
        let org = OrgHandle {
            requests,
            health,
            committed: broadcast::channel(8).0,
            reads: None,
        };
        (org, actor, alive)
    }

    /// A project with the seat `p/build` bound to session `s` on pane `%1`.
    fn seated() -> OrgState {
        let now = Utc::now();
        let id: AgentId = "p/build".parse().unwrap();
        let mut state = OrgState::default();
        for (seq, event) in [
            OrgEvent::ProjectRegistered {
                project_id: id.project.clone(),
                root: "/project".into(),
            },
            OrgEvent::AgentAdopted {
                agent_id: id,
                pane: "%1".into(),
                session_id: Some("s".into()),
            },
        ]
        .into_iter()
        .enumerate()
        {
            state.apply(seq as u64 + 1, now, &event).unwrap();
        }
        state
    }

    fn report(stops: &mut TurnStops, error: Option<&'static str>) {
        stops.observe("s".into(), "%1".into(), error, Utc::now());
    }

    /// Plays the actor for one note: answers the worker's look, takes its
    /// message and returns the body. The outer timeout is a hang guard only.
    async fn note_sent(actor: &mut mpsc::Receiver<Request>, held: Option<Request>) -> String {
        let script = async {
            let look = match held {
                Some(look) => look,
                None => actor.recv().await.expect("a look at the organisation"),
            };
            let Request::Snapshot(reply) = look else {
                panic!("expected a snapshot request");
            };
            reply.send(seated()).unwrap();
            let Some(Request::Execute { command, reply, .. }) = actor.recv().await else {
                panic!("expected a note");
            };
            let OrgCommand::SendMessage(note) = *command else {
                panic!("expected a message");
            };
            let done = TaskCommit {
                events: Vec::new(),
                before: None,
            };
            reply.send(Ok(done)).ok();
            note.body
        };
        tokio::time::timeout(Duration::from_secs(20), script)
            .await
            .expect("no note was sent")
    }

    // Review M3. Break caught: the clean stop travels in the same bounded queue
    // as the errors, so with the worker held on a slow look and the queue full
    // of repeats the reset is dropped, and the next episode's error is taken
    // for a repeat: one note instead of two.
    #[tokio::test]
    async fn a_clean_stop_ends_the_episode_even_when_the_queue_is_full() {
        let (org, mut actor, _alive) = scripted();
        let mut stops = org.turn_stops();
        report(&mut stops, Some("content_flag"));
        // The worker now waits on its first look; the queue is empty again.
        let held = actor.recv().await;
        for _ in 0..9 {
            report(&mut stops, Some("transient")); // eight fit, the ninth is dropped
        }
        report(&mut stops, None); // no room is left for it
        assert!(note_sent(&mut actor, held).await.contains("(content_flag)"));
        // The worker drains the repeats without a request. Send the next
        // episode's error once it has room.
        drop(stops.errors.reserve().await.unwrap());
        report(&mut stops, Some("limit"));
        assert!(note_sent(&mut actor, None).await.contains("(limit)"));
    }

    // Review M4. Break caught: the worker outlives its connection, drains what
    // was buffered and submits a note after the seat's harness has gone.
    #[tokio::test]
    async fn a_worker_whose_connection_is_gone_sends_nothing_more() {
        let (org, mut actor, _alive) = scripted();
        let mut stops = org.turn_stops();
        report(&mut stops, Some("content_flag"));
        let Some(Request::Snapshot(held)) = actor.recv().await else {
            panic!("expected a snapshot request");
        };
        report(&mut stops, Some("limit")); // buffered behind the held look
        drop((stops, org)); // the connection goes
        held.send(seated()).ok();
        // The worker held the last request sender. The actor sees the channel
        // close, not a note for the first stop or a look for the second.
        let next = tokio::time::timeout(Duration::from_secs(20), actor.recv())
            .await
            .expect("the worker is still running");
        assert!(next.is_none(), "the worker sent a request after disconnect");
    }

    // Review M4, round 2. Break caught: the connection goes while a note
    // waits on its reporting-line read. The read ends before the note is
    // polled again, the note runs on and submits its message: the actor keeps
    // a submitted command, so the manager is told about a harness that left.
    #[tokio::test(start_paused = true)]
    async fn a_note_whose_connection_goes_during_its_read_is_not_submitted() {
        use std::{future::Future, pin::Pin, task::Poll};
        async fn waits<F: Future + Unpin>(work: &mut F) -> bool {
            std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *work).poll(cx).is_pending())).await
        }
        let (org, mut actor, _alive) = scripted();
        // Another reader holds the only slot: this note's read cannot start.
        let files = Arc::new(Semaphore::new(1));
        let _reading = files.clone().acquire_owned().await.unwrap();
        let (gone, stop) = (CancellationToken::new(), stop("s", "%1"));
        let mut note = Box::pin(note(&org, &stop, &files, &gone));
        assert!(waits(&mut note).await, "the note asks for its look first");
        let Ok(Request::Snapshot(look)) = actor.try_recv() else {
            panic!("expected a snapshot request");
        };
        look.send(seated()).unwrap();
        assert!(waits(&mut note).await, "the note waits on its read");
        gone.cancel(); // the connection goes
                       // The paused clock runs to the read's deadline; only then is the note
                       // polled again, with its read over and its connection gone.
        assert!(!note.await, "the note reported itself sent");
        assert!(
            actor.try_recv().is_err(),
            "a note was submitted after its connection had gone"
        );
    }

    fn stop(session: &str, pane: &str) -> ErrorStop {
        ErrorStop {
            session: session.into(),
            pane: pane.into(),
            class: "content_flag",
            at: Utc::now(),
            seq: 1,
        }
    }

    // Break caught: a note about whatever seat sits on a pane, for a session
    // that seat is not bound to: a stray harness in a seat's pane, or the late
    // frame of a session the seat is clearing away.
    #[test]
    fn only_the_session_bound_to_a_live_seat_is_that_seats_stop() {
        let now = Utc::now();
        let id: AgentId = "p/build".parse().unwrap();
        let mut state = OrgState::default();
        for (seq, event) in [
            OrgEvent::ProjectRegistered {
                project_id: id.project.clone(),
                root: "/project".into(),
            },
            OrgEvent::AgentAdopted {
                agent_id: id.clone(),
                pane: "%1".into(),
                session_id: Some("s".into()),
            },
        ]
        .into_iter()
        .enumerate()
        {
            state.apply(seq as u64 + 1, now, &event).unwrap();
        }
        assert_eq!(
            bound_seat(&state, &stop("s", "%1")).map(|a| &a.id),
            Some(&id)
        );
        assert!(bound_seat(&state, &stop("other", "%1")).is_none());
        assert!(bound_seat(&state, &stop("s", "%2")).is_none());
        let clear = OrgEvent::AgentClearRequested { agent_id: id };
        state.apply(3, now, &clear).unwrap();
        assert!(bound_seat(&state, &stop("s", "%1")).is_none());
    }
}
