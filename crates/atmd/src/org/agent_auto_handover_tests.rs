//! The handover watcher on the handover tests' rig: a real organisation
//! actor, a real registry, real role files, the recorder for the clear. The
//! test plays the message runtime and the agent, as there, and moves the
//! watcher's clock by hand. Every wait is on a committed event, on the
//! recorder, or on the clock being asked for a time; nothing sleeps.

use super::super::agent_auto_handover::{
    spawn_watch, start_lines, still_shows, why, Retry, Timer, Tried,
};
use super::super::start_line::start_line;
use super::*;
use atm_core::{BackgroundActivity, LifecycleContext, SessionView};
use atm_org::auto_handover::{handover_settings, HandoverSettings};
use atm_org::idle::HandoverReason;
use atm_org::{DecisionCommand, DecisionKind, DecisionRequest};
use atm_protocol::{ClientMessage, DaemonMessage};
use chrono::{DateTime, TimeDelta, TimeZone};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{watch, RwLock};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap()
}

fn after(secs: i64) -> DateTime<Utc> {
    t0() + TimeDelta::seconds(secs)
}

/// A clock the test moves. Every time it is asked for is reported, so a test
/// can wait until the watcher has asked to be woken.
struct Clock {
    now: watch::Sender<DateTime<Utc>>,
    asked: mpsc::UnboundedSender<DateTime<Utc>>,
    /// One for every handover that told the watcher it cleared nothing.
    reported: mpsc::UnboundedSender<()>,
}

impl Timer for Clock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.borrow()
    }
    fn at(&self, at: DateTime<Utc>) -> Deadline {
        let _ = self.asked.send(at);
        let mut now = self.now.subscribe();
        Box::pin(async move {
            if now.wait_for(|now| *now >= at).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }
    fn reported(&self) {
        let _ = self.reported.send(());
    }
}

const ON: &str = "auto_handover = ['context']";

struct Auto {
    rig: Rig,
    clock: Arc<Clock>,
    asked: mpsc::UnboundedReceiver<DateTime<Utc>>,
    reported: mpsc::UnboundedReceiver<()>,
    /// A second reader of the committed events, for the probe's notes only.
    fence: broadcast::Receiver<Arc<Envelope>>,
    /// How many sessions the probe has had.
    probes: u32,
}

impl Auto {
    /// The rig with the watcher running and `keys` in the worker's role file.
    async fn new(keys: &str) -> Self {
        Self::with_rig(Rig::new().await, keys).await
    }

    async fn with_rig(rig: Rig, keys: &str) -> Self {
        let (asked, asks) = mpsc::unbounded_channel();
        let (reported, reports) = mpsc::unbounded_channel();
        let clock = Arc::new(Clock {
            now: watch::Sender::new(t0()),
            asked,
            reported,
        });
        let mut auto = Self {
            fence: rig.org.committed.subscribe(),
            rig,
            clock,
            asked: asks,
            reported: reports,
            probes: 0,
        };
        auto.role("worker", keys);
        // A third agent, switched off and with no manager: see `settled`.
        auto.rig
            .agent("probe", "+++\nharness='pi'\n+++\n", "%9", None)
            .await;
        auto.rig.kinds();
        spawn_watch(
            auto.rig.service.clone(),
            auto.clock.clone(),
            auto.rig.cancel.clone(),
        );
        auto
    }

    /// Writes `name`'s role file with `keys` in its front matter.
    fn role(&self, name: &str, keys: &str) {
        let text = format!("+++\nharness = 'pi'\nmanager = 'lead'\n{keys}\n+++\nWork\n");
        self.file(name, &text);
    }

    fn file(&self, name: &str, text: &str) {
        let roles = self.rig.root.join(".atm/roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join(format!("{name}.md")), text).unwrap();
    }

    fn set(&self, now: DateTime<Utc>) {
        self.clock.now.send_replace(now);
    }

    /// An independent idle wake, re-requested after every settled outcome.
    async fn admission_timer(&mut self) {
        self.role(
            "timer",
            "auto_handover = ['idle']\ncache_minutes = 60\nidle_minutes = 45",
        );
        self.rig
            .agent(
                "timer",
                "+++\nharness='pi'\n+++\nTimer",
                "%8",
                Some("timer-1"),
            )
            .await;
        self.rig.turn("timer-1").await;
        self.asked_for(after(2700)).await;
    }

    /// Returns once a handover that cleared nothing has told the watcher so.
    /// The watcher may not have taken that yet.
    async fn reported(&mut self) {
        tokio::time::timeout(GUARD, self.reported.recv())
            .await
            .expect("no handover reported its end")
            .unwrap();
    }

    /// Returns once the watcher has asked the clock for `at`.
    async fn asked_for(&mut self, at: DateTime<Utc>) {
        tokio::time::timeout(GUARD, async {
            while self.asked.recv().await.unwrap() != at {}
        })
        .await
        .unwrap_or_else(|_| panic!("the watcher never asked for {at}"));
    }

    /// The committed events up to and including the next of `kind`, the
    /// probe's own left out.
    async fn until(&mut self, kind: &str) -> Vec<Arc<Envelope>> {
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(GUARD, self.rig.committed.recv())
                .await
                .unwrap_or_else(|_| panic!("no {kind} was committed after {events:?}"))
                .unwrap();
            if probes(&event) {
                continue;
            }
            let last = event.kind == kind;
            events.push(event);
            if last {
                return events;
            }
        }
    }

    /// The next message: no event comes before it but those of `between`.
    async fn message(&mut self, between: &[&str]) -> (String, String) {
        let events = self.until("msg.sent").await;
        assert_eq!(kinds(&events), [between, &["msg.sent"]].concat());
        let sent = events.last().unwrap();
        (
            sent.body["to"].as_str().unwrap().to_owned(),
            sent.body["body"].as_str().unwrap().to_owned(),
        )
    }

    /// The save request the watcher's handover queued for `name`, with no
    /// event before it but those of `between`; its audit follows.
    async fn save_requested(&mut self, name: &str, between: &[&str]) -> MessageId {
        let request = save_request(&id(name), &self.rig.memory(name));
        assert_eq!(
            self.message(between).await,
            (format!("p/{name}"), request.body)
        );
        let audit = self.until("agent.save_requested").await;
        assert_eq!(kinds(&audit), ["agent.save_requested"]);
        serde_json::from_value(audit[0].body["message_id"].clone()).unwrap()
    }

    /// Returns once the watcher has dealt with every registry event sent
    /// so far.
    ///
    /// The probe ends a turn at the line in a session of its own. The
    /// watcher takes registry events in order and sends a note at the line
    /// before it takes the next one, so the probe's note is behind
    /// everything the watcher did about the events before it: its notes are
    /// committed, and the clock has been asked for the deadline of every
    /// handover it started.
    async fn caught_up(&mut self) {
        self.probes += 1;
        let session = format!("probe-{}", self.probes);
        self.rig.bind("probe", &session, "%9").await;
        self.rig.share(&session, 600).await;
        self.rig.turn(&session).await;
        tokio::time::timeout(GUARD, async {
            while !noted(&self.fence.recv().await.unwrap()) {}
        })
        .await
        .expect("the probe was not noted");
    }

    /// How many handovers the watcher has started since the last call. It
    /// asks the clock for a handover's deadline before it starts one, ten
    /// minutes from now at the context line.
    fn started(&mut self) -> usize {
        let deadline = self.clock.now() + TimeDelta::seconds(600);
        std::iter::from_fn(|| self.asked.try_recv().ok())
            .filter(|at| *at == deadline)
            .count()
    }

    /// Up to now the watcher has sent nothing and started no handover; the
    /// only events committed are those of `between`.
    async fn quiet(&mut self, between: &[&str]) {
        self.caught_up().await;
        let committed: Vec<_> = std::iter::from_fn(|| self.rig.committed.try_recv().ok())
            .filter(|event| !probes(event))
            .collect();
        assert_eq!(kinds(&committed), between);
        assert_eq!(self.started(), 0);
    }

    /// The watcher has started exactly one handover since the last look.
    async fn one_started(&mut self) {
        self.caught_up().await;
        assert_eq!(self.started(), 1);
    }

    /// Queues `content` and reads its own event off the stream.
    async fn send(&mut self, content: MessageContent) -> MessageId {
        let sent = self.rig.run(OrgCommand::SendMessage(content)).await;
        let id = MessageId::new(sent[0].seq);
        let events = self.until("msg.sent").await;
        assert_eq!(events.last().unwrap().seq, id.seq());
        id
    }

    /// A queued message to `name` that is not a save request.
    async fn mail(&mut self, name: &str) -> MessageId {
        self.send(MessageContent {
            delivery_notice: None,
            from: Address::Owner,
            to: Address::Agent(id(name)),
            kind: MessageKind::Note,
            body: "Read this".into(),
            attachments: Vec::new(),
            task: None,
            post: None,
        })
        .await
    }

    /// `message_id` is confirmed in `session` without a turn starting.
    async fn confirm(&self, message_id: MessageId, session: &str, pane: &str) {
        self.rig
            .run(OrgCommand::DeliveryAttempted {
                message_id,
                attempt: 1,
                pane: pane.into(),
            })
            .await;
        self.rig
            .run(OrgCommand::Delivered {
                message_id,
                session_id: session.into(),
                confirmation: "prompt".into(),
            })
            .await;
    }
}

/// The note at the line for the probe.
fn noted(event: &Envelope) -> bool {
    event.kind == "msg.sent" && event.body["body"] == line_note("probe", 60)
}

/// An event of the probe's own: its sessions' bindings and its notes.
fn probes(event: &Envelope) -> bool {
    event.body["agent_id"] == "p/probe" || noted(event)
}

fn kinds(events: &[Arc<Envelope>]) -> Vec<&str> {
    events.iter().map(|event| event.kind.as_str()).collect()
}

const DELIVERY: [&str; 2] = ["msg.delivery_attempted", "msg.delivered"];

// Break caught: queue/audit failure is mistaken for a silent preflight refusal,
// returning the automatic attempt uncounted or sending both manual and
// automatic notes.
#[tokio::test]
async fn admission_automatic_write_failures_keep_the_attempt_and_report_once() {
    for boundary in [AdmissionWrite::Queue, AdmissionWrite::Audit] {
        let mut rig = Rig::new().await;
        let mut gate = rig.gate(boundary);
        let mut auto = Auto::with_rig(rig, ON).await;
        auto.rig.share("s1", 630).await;
        auto.rig.turn("s1").await;
        let held = gate.take().await;
        assert_eq!(auto.started(), 1);
        let (request, expected) = match boundary {
            AdmissionWrite::Queue => {
                let (reply, committed) = commit_held_save(&auto.rig.org, held).await;
                let request = MessageId::new(committed.unwrap().unwrap()[0].seq);
                reply
                    .send(Err(super::super::OrgServiceError::Timeout))
                    .unwrap();
                (request, "could not confirm the save request for p/worker: organisation request timed out; accepted work may still complete; a request may be queued or already delivered; nothing was cleared; inspect `atm inbox --for p/worker` before retrying".to_owned())
            }
            AdmissionWrite::Audit => {
                let super::super::Request::Execute { command, reply, .. } = held else {
                    panic!("not a write")
                };
                let OrgCommand::SaveRequested { message_id, .. } = command.as_ref() else {
                    panic!("not a save audit")
                };
                reply
                    .send(Err(super::super::OrgServiceError::Timeout))
                    .unwrap();
                (*message_id, audit_failure(*message_id))
            }
        };
        // The retained shared handover sends its own notice; wait for that
        // actual commit, not an unrelated cycle through the policy watcher.
        tokio::time::timeout(GUARD, async {
            loop {
                let event = auto.fence.recv().await.unwrap();
                if event.kind == "msg.sent"
                    && event.body["body"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("automatic handover of p/worker"))
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let state = auto.rig.state().await;
        let notes: Vec<_> = state
            .messages()
            .filter(|m| m.content.body.starts_with("automatic handover of p/worker"))
            .collect();
        assert_eq!(
            notes.len(),
            1,
            "post-preflight failure was silently discarded"
        );
        assert_eq!(notes[0].content.to, Address::Agent(id("lead")));
        assert_eq!(
            notes[0].content.body,
            format!(
            "automatic handover of p/worker (context 63%, line 60%) did not complete: {expected}.{}",
            attempt(1)
        )
        );
        assert_eq!(
            state.message(&request).unwrap().status,
            DeliveryStatus::Queued
        );
        assert!(!state
            .messages()
            .any(|m| m.content.body.starts_with("handover of ")));
        assert!(auto.rig.cleared.try_recv().is_err());
        auto.rig.kinds();
        auto.rig.turn("s1").await;
        auto.quiet(&[]).await;
        assert_eq!(
            auto.rig
                .state()
                .await
                .messages()
                .filter(|m| m.content.body.starts_with("automatic handover of p/worker"))
                .count(),
            1
        );
    }
}

// Break caught: an automatic preflight refusal is noted or consumes the attempt.
#[tokio::test]
async fn admission_automatic_preflight_refusal_stays_silent_and_allows_retry() {
    struct RefuseFirst {
        gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
        recorder: Arc<Recorder>,
    }
    impl Clearer for RefuseFirst {
        fn respawn_saved(
            &self,
            target: SavedSeat,
            rows: broadcast::Receiver<crate::registry::SessionEvent>,
            caller: CallContext,
            server: Option<String>,
        ) -> Answer<(String, ClearOutcome)> {
            self.recorder.respawn_saved(target, rows, caller, server)
        }
        fn available(
            &self,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send>> {
            let gate = self.gate.lock().unwrap().take();
            Box::pin(async move {
                if let Some((entered, release)) = gate {
                    entered.send(()).unwrap();
                    release.await.unwrap();
                    return Err(AgentError::Unavailable("preflight unavailable".into()));
                }
                Ok(())
            })
        }
        fn clear(
            &self,
            target: SavedSeat,
            rows: broadcast::Receiver<crate::registry::SessionEvent>,
            retry_before: Option<tokio::time::Instant>,
            finish_by: tokio::time::Instant,
        ) -> Answer<ClearAttempt> {
            self.recorder.clear(target, rows, retry_before, finish_by)
        }
    }
    let mut rig = Rig::new().await;
    let (entered, entry) = oneshot::channel();
    let (release, released) = oneshot::channel();
    rig.service = Handovers::new(
        rig.org.clone(),
        rig.registry.clone(),
        Arc::new(RefuseFirst {
            gate: Mutex::new(Some((entered, released))),
            recorder: rig.recorder.clone(),
        }),
        rig.service_stop.clone(),
    );
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.admission_timer().await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    tokio::time::timeout(GUARD, entry).await.unwrap().unwrap();
    while auto.asked.try_recv().is_ok() {}
    release.send(()).unwrap();
    auto.asked_for(after(2700)).await;
    assert_eq!(
        auto.rig.state().await.messages().count(),
        0,
        "preflight refusal sent a request or note"
    );
    assert!(auto.rig.cleared.try_recv().is_err());
    auto.rig.kinds();
    auto.rig.turn("s1").await;
    auto.one_started().await;
    let request = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(request, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "retry saved").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.message(&["msg.delivery_attempted", "msg.delivered", "agent.saved"])
        .await;
    assert_eq!(auto.rig.cleared.try_recv().unwrap(), id("worker"));
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
}

// A seat's turn ends at its line while a background helper runs. The handover
// is refused at admission: no request, no note, and the attempt comes back. The
// turn that the helper's result starts ends later and brings the next look.
#[tokio::test]
async fn admission_automatic_helper_refusal_stays_silent_and_allows_retry() {
    struct HelperFirst {
        gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
        recorder: Arc<Recorder>,
    }
    impl Clearer for HelperFirst {
        fn respawn_saved(
            &self,
            target: SavedSeat,
            rows: broadcast::Receiver<crate::registry::SessionEvent>,
            caller: CallContext,
            server: Option<String>,
        ) -> Answer<(String, ClearOutcome)> {
            self.recorder.respawn_saved(target, rows, caller, server)
        }
        fn available(&self) -> Answer<()> {
            Box::pin(async { Ok(()) })
        }
        fn clear(
            &self,
            target: SavedSeat,
            rows: broadcast::Receiver<crate::registry::SessionEvent>,
            retry_before: Option<tokio::time::Instant>,
            finish_by: tokio::time::Instant,
        ) -> Answer<ClearAttempt> {
            self.recorder.clear(target, rows, retry_before, finish_by)
        }
        fn clear_veto(&self, _agent: &AgentId) -> Answer<Option<&'static str>> {
            let gate = self.gate.lock().unwrap().take();
            Box::pin(async move {
                let Some((entered, release)) = gate else {
                    return Ok(None);
                };
                entered.send(()).unwrap();
                release.await.unwrap();
                Ok(Some(HELPER))
            })
        }
    }
    let mut rig = Rig::new().await;
    let (entered, entry) = oneshot::channel();
    let (release, released) = oneshot::channel();
    rig.service = Handovers::new(
        rig.org.clone(),
        rig.registry.clone(),
        Arc::new(HelperFirst {
            gate: Mutex::new(Some((entered, released))),
            recorder: rig.recorder.clone(),
        }),
        rig.service_stop.clone(),
    );
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.admission_timer().await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    tokio::time::timeout(GUARD, entry).await.unwrap().unwrap();
    while auto.asked.try_recv().is_ok() {}
    release.send(()).unwrap();
    // The watcher has taken the attempt back once it asks for its next wake.
    auto.asked_for(after(2700)).await;
    assert_eq!(
        auto.rig.state().await.messages().count(),
        0,
        "the refusal sent a request or a note"
    );
    assert!(auto.rig.cleared.try_recv().is_err());
    auto.rig.kinds();
    // The helper has ended: the turn its result started ends.
    auto.rig.turn("s1").await;
    auto.one_started().await;
    let request = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(request, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "saved after the helper").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.message(&["msg.delivery_attempted", "msg.delivered", "agent.saved"])
        .await;
    assert_eq!(auto.rig.cleared.try_recv().unwrap(), id("worker"));
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
}

// The pure parts.

#[test]
fn a_handover_that_cleared_nothing_gives_its_session_back_with_its_count() {
    // A handover runs: closed, started after two turn ends were seen.
    let running = Tried {
        used: u32::MAX,
        turn_ends: 2,
        ..Tried::default()
    };
    assert!(running.closed(Some(90), after(9_999)));
    // Refused at admission: no save was asked for, none is counted, and the
    // session may be tried at any look.
    let mut refused = running;
    refused.ended(0, None, t0());
    assert_eq!(refused, Tried { used: 0, ..running });
    assert!(!refused.closed(Some(20), t0()));
    // Admitted and failed after its job saw registry update 30 (the save
    // turn ended then). Only a later turn end or the minute unlocks it.
    let mut failed = running;
    failed.ended(1, Some(Some(30)), t0());
    let retry = Retry {
        at: after(60),
        after: Some(30),
        wake: Some(after(60)),
    };
    assert_eq!(
        failed,
        Tried {
            used: 1,
            retry: Some(retry),
            ..running
        }
    );
    // The save turn's own end, a share that moves, time short of the minute.
    assert!(failed.closed(Some(30), t0()));
    assert!(failed.closed(Some(30), after(59)));
    // A newer turn end, at once; or the minute, with no turn at all.
    assert!(!failed.closed(Some(37), t0()));
    assert!(!failed.closed(Some(30), after(60)));
    // Without a witnessed update on either side, only the minute counts.
    assert!(failed.closed(None, after(59)));
    let mut no_update = running;
    no_update.ended(1, Some(None), t0());
    assert!(no_update.closed(Some(99), after(59)));
    assert!(!no_update.closed(None, after(60)));
    // The third failure closes the session for good.
    let mut last = running;
    last.ended(3, Some(Some(30)), t0());
    assert_eq!(last.retry, None);
    assert!(last.closed(Some(99), after(9_999)));
}

#[test]
fn the_note_says_why_in_the_seats_own_numbers() {
    let settings = |keys: &str| -> HandoverSettings {
        let role = format!("+++\nharness = 'pi'\n{keys}\n+++\n");
        handover_settings(&atm_org::parse_role("worker", &role).unwrap().config).unwrap()
    };
    let idle = Duration::from_secs(48 * 60 + 59);
    assert_eq!(
        why(
            HandoverReason::ContextLine,
            72.6,
            &settings("context_line = 70"),
            idle
        ),
        "context 73%, line 70%"
    );
    let cached = settings("auto_handover = ['idle']\ncache_minutes = 60");
    assert_eq!(
        why(HandoverReason::ContextLine, 61.0, &cached, idle),
        "context 61%, line 60%"
    );
    assert_eq!(
        why(HandoverReason::CacheExpiring, 12.0, &cached, idle),
        "idle 48 min; nothing it waits for comes before its cache expires at 60 min"
    );
}

#[tokio::test]
async fn only_start_lines_delivered_to_the_session_are_counted() {
    let mut auto = Auto::new("").await;
    let (worker, s1) = (id("worker"), SessionId::new("s1"));
    let count = |state: &OrgState| start_lines(state, &worker, &s1);
    assert_eq!(count(&auto.rig.state().await), 0);
    // Other mail, a start line still queued, one to another agent, and one
    // delivered to another session of the worker: none counts.
    let other = auto.mail("worker").await;
    auto.confirm(other, "s1", "%1").await;
    let queued = auto.send(start_line(&worker)).await;
    let leads = auto.send(start_line(&id("lead"))).await;
    auto.confirm(leads, "s1", "%0").await;
    assert_eq!(count(&auto.rig.state().await), 0);
    auto.confirm(queued, "s0", "%1").await;
    assert_eq!(count(&auto.rig.state().await), 0);
    let here = auto.send(start_line(&worker)).await;
    auto.confirm(here, "s1", "%1").await;
    assert_eq!(count(&auto.rig.state().await), 1);
}

#[test]
fn a_row_that_has_moved_on_is_not_the_row_that_was_judged() {
    let mut row = SessionDomain::new(
        SessionId::new("s1"),
        AgentType::GeneralPurpose,
        Model::Unknown,
    );
    row.apply_lifecycle_event(&LifecycleEvent::Idle);
    let idle = SessionView::from_domain(&row);
    assert_eq!(idle.status, SessionStatus::Idle);
    assert!(still_shows(&idle, idle.context_percentage, false));
    assert!(!still_shows(&idle, idle.context_percentage + 1.0, false));
    assert!(!still_shows(&idle, idle.context_percentage, true));
    let background = SessionView {
        activity_detail: Some("1 bg task".into()),
        ..idle.clone()
    };
    assert!(!still_shows(&background, idle.context_percentage, false));
    assert!(still_shows(&background, idle.context_percentage, true));
    row.apply_lifecycle_event(&LifecycleEvent::WorkingStart);
    let working = SessionView::from_domain(&row);
    assert!(!still_shows(&working, working.context_percentage, false));
}

// The watcher.

#[tokio::test]
async fn a_seat_that_is_switched_on_is_handed_over_at_the_line_with_one_note() {
    let rig = Rig::new().await;
    rig.register_chief().await;
    let mut auto = Auto::with_rig(rig, ON).await;
    // Below the line nothing is asked.
    auto.rig.share("s1", 599).await;
    auto.rig.turn("s1").await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    // No command was given: the daemon asks the worker to save, and sends
    // no note at the line first.
    let request = auto.save_requested("worker", &[]).await;
    let (release, gate) = oneshot::channel();
    *auto.rig.recorder.clear_gate.lock().unwrap() = Some(gate);
    auto.rig.deliver(request, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "state").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(
        tokio::time::timeout(GUARD, auto.rig.cleared.recv())
            .await
            .unwrap(),
        Some(id("worker"))
    );
    // The outcome belongs to the current manager, not to the one used
    // at admission. A clear reply without a start-line id is not success.
    auto.file(
        "worker",
        &format!("+++\nharness = 'pi'\n{ON}\nmanager = 'org/chief'\n+++\nWork"),
    );
    release.send(()).unwrap();
    assert_eq!(
        auto.message(&[DELIVERY.as_slice(), &["agent.saved"]].concat())
            .await,
        (
            "org/chief".to_owned(),
            format!(
                "automatic handover of p/worker (context 63%, line 60%) did not complete: \
                 saved ({request}); clear confirmed; resume not confirmed: the start line could not be identified."
            )
        )
    );
    // The recorder cleared nothing, so the worker is still in that session:
    // another turn end above the line starts no second handover.
    auto.rig.share("s1", 700).await;
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
}

#[tokio::test]
async fn a_seat_that_is_off_is_noted_at_its_own_line() {
    let mut auto = Auto::new("context_line = 70").await;
    auto.rig.share("s1", 650).await;
    auto.rig.turn("s1").await;
    auto.rig.share("s1", 700).await;
    assert_eq!(
        auto.message(&[]).await,
        (
            "p/lead".to_owned(),
            "agent p/worker is at 70% of its context (line 70%). \
             Hand it over: atm agent handover p/worker"
                .to_owned()
        )
    );
}

#[tokio::test]
async fn the_role_file_is_read_at_every_turn_end() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 500).await;
    auto.rig.turn("s1").await;
    // Switched off by an edit: the next turn end gets the note, no handover.
    auto.role("worker", "");
    auto.rig.share("s1", 650).await;
    auto.rig.turn("s1").await;
    assert_eq!(
        auto.message(&[]).await,
        ("p/lead".to_owned(), line_note("worker", 65))
    );
    // Switched on again, with no respawn: the session that was noted is
    // handed over at its next turn end.
    auto.role("worker", ON);
    auto.rig.turn("s1").await;
    auto.one_started().await;
    auto.save_requested("worker", &[]).await;
}

#[tokio::test]
async fn a_role_file_that_is_not_valid_is_off() {
    let mut auto = Auto::new(ON).await;
    // A session of its own for every file: a session is noted once.
    for (session, text) in [
        ("n1", "auto_handover = ['context']"),
        (
            "n2",
            "+++\nharness = 'pi'\nauto_handover = ['context', 'later']\n+++\n",
        ),
        ("n3", "+++\nharness = 'pi'\nauto_handover = ['idle']\n+++\n"),
    ] {
        auto.file("worker", text);
        auto.rig.bind("worker", session, "%1").await;
        auto.rig.share(session, 650).await;
        auto.rig.turn(session).await;
        assert_eq!(
            auto.message(&["agent.session_bound"]).await,
            ("p/lead".to_owned(), line_note("worker", 65)),
            "{text}"
        );
    }
}

/// What follows an automatic handover's failure note: which attempt it was.
fn attempt(number: u32) -> String {
    if number < 3 {
        format!(
            " Attempt {number} of 3; if a handover is still due, atm tries again at its next \
             turn end, or after a minute if it stays idle."
        )
    } else {
        " Attempt 3 of 3. Nothing more is tried automatically in this session. \
         By hand: atm agent handover p/worker"
            .to_owned()
    }
}

// Break caught: one failed save excludes the session for good (13 of 99
// automatic handovers ended "unchanged"), or a seat that never saves is asked
// without end.
#[tokio::test]
async fn a_failed_save_is_asked_again_at_the_next_turn_end_three_times_at_most() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let memory = auto.rig.memory("worker");
    for number in 1..=3 {
        auto.one_started().await;
        let request = auto.save_requested("worker", &[]).await;
        // The worker ends its save turn and has written nothing.
        auto.rig.deliver(request, "s1", "%1").await;
        auto.rig.report("s1", LifecycleEvent::Idle).await;
        assert_eq!(
            auto.message(&DELIVERY).await,
            (
                "p/lead".to_owned(),
                format!(
                    "automatic handover of p/worker (context 63%, line 60%) did not complete: \
                     p/worker ended its save turn and there is no memory file at {}; nothing was \
                     cleared.{}",
                    memory.display(),
                    attempt(number)
                )
            )
        );
        assert!(auto.rig.cleared.try_recv().is_err());
        if number < 3 {
            // The watcher has the session back once it asks for its minute.
            auto.asked_for(after(60)).await;
        }
        // The next turn end at the line in that session.
        auto.rig.turn("s1").await;
    }
    // After the third failure: no request, no note, whatever the share.
    auto.quiet(&[]).await;
    auto.rig.share("s1", 700).await;
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
    // A new session has attempts of its own.
    auto.rig.bind("worker", "s2", "%1").await;
    auto.rig.share("s2", 640).await;
    auto.rig.turn("s2").await;
    auto.one_started().await;
    auto.save_requested("worker", &["agent.session_bound"])
        .await;
}

// Break caught: a seat that fails its save and then stays idle is never
// looked at again, because no turn ends in it.
#[tokio::test]
async fn a_seat_that_stays_idle_after_a_failed_save_is_asked_again_after_a_minute() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    let (_, body) = auto.message(&DELIVERY).await;
    assert!(body.ends_with(&attempt(1)), "{body}");
    auto.asked_for(after(60)).await;
    // Until the minute is over nothing is asked.
    auto.quiet(&[]).await;
    auto.set(after(60));
    auto.one_started().await;
    let second = auto.save_requested("worker", &[]).await;
    assert_ne!(second, first);
    // This time the worker saves, and its session is cleared.
    auto.rig.deliver(second, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "state").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.message(&[DELIVERY.as_slice(), &["agent.saved"]].concat())
        .await;
    assert_eq!(auto.rig.cleared.try_recv().unwrap(), id("worker"));
    // A session that was cleared is not asked again, even when the recorder
    // leaves the worker in it.
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
}

/// An unchanged save of the worker in `s1`: the request is delivered, its
/// turn ends with nothing written, and the failure's note has been sent.
/// The watcher's wake for the retry is not waited for.
async fn fail_a_save(auto: &mut Auto, session: &str, number: u32, between: &[&str]) {
    let request = auto.save_requested("worker", between).await;
    auto.rig.deliver(request, session, "%1").await;
    auto.rig.report(session, LifecycleEvent::Idle).await;
    let (_, body) = auto.message(&DELIVERY).await;
    assert!(body.ends_with(&attempt(number)), "{body}");
}

// Break caught (review 203, finding 3): the count belonged to the agent's
// last session, so a seat that came back to a session whose three attempts
// were spent was asked a fourth time.
#[tokio::test]
async fn a_session_keeps_its_count_when_the_seat_returns_to_it() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    for number in 1..=3 {
        auto.one_started().await;
        fail_a_save(&mut auto, "s1", number, &[]).await;
        auto.reported().await;
        auto.rig.turn("s1").await;
    }
    auto.quiet(&[]).await;
    // Another session, with one failed attempt of its own.
    auto.rig.bind("worker", "s2", "%1").await;
    auto.rig.share("s2", 640).await;
    auto.rig.turn("s2").await;
    auto.one_started().await;
    let request = auto
        .save_requested("worker", &["agent.session_bound"])
        .await;
    auto.rig.deliver(request, "s2", "%1").await;
    auto.rig.report("s2", LifecycleEvent::Idle).await;
    auto.message(&DELIVERY).await;
    auto.reported().await;
    // Back in the first one: its attempts are still spent.
    auto.rig
        .run(OrgCommand::SessionBound {
            agent_id: id("worker"),
            session_id: "s1".into(),
        })
        .await;
    auto.rig.turn("s1").await;
    auto.quiet(&["agent.session_bound"]).await;
    // And the second one goes on from its own count.
    auto.rig
        .run(OrgCommand::SessionBound {
            agent_id: id("worker"),
            session_id: "s2".into(),
        })
        .await;
    auto.rig.turn("s2").await;
    auto.one_started().await;
    fail_a_save(&mut auto, "s2", 2, &["agent.session_bound"]).await;
}

// Break caught (review 203, finding 4): the idle row's share moved after a
// failed save, the watcher looked, and asked again at once, although no turn
// had ended and the minute its note promises had not passed.
#[tokio::test]
async fn a_share_that_moves_after_a_failed_save_is_not_a_reason_to_ask_again() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    fail_a_save(&mut auto, "s1", 1, &[]).await;
    auto.asked_for(after(60)).await;
    auto.rig.share("s1", 640).await;
    auto.set(after(59));
    auto.rig.share("s1", 650).await;
    auto.quiet(&[]).await;
    // The minute: asked again, for the share as it is now.
    auto.set(after(60));
    let (to, body) = auto.message(&[]).await;
    assert_eq!(to, "p/worker");
    assert!(body.starts_with("Handover: "), "{body}");
}

// Break caught (review 203, the `biased` select): a handover's end and the
// end of its own save turn reach the watcher together, and in the wrong
// order the save turn passed for the next turn end. The watcher is held in an
// unrelated look until both wait for it, then takes them in whatever order
// its select picks; other seats' traffic is in the same queue.
#[tokio::test]
async fn a_save_turns_own_end_is_never_the_turn_end_a_retry_waits_for() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for _ in 0..12 {
        let mut rig = Rig::new().await;
        let armed = Arc::new(AtomicBool::new(false));
        let mut gate = rig.gate_request({
            let armed = armed.clone();
            move |r| matches!(r, super::super::Request::Snapshot(_)) && armed.load(Ordering::SeqCst)
        });
        let mut auto = Auto::with_rig(rig, ON).await;
        auto.rig.share("s1", 630).await;
        auto.rig.turn("s1").await;
        auto.one_started().await;
        let request = auto.save_requested("worker", &[]).await;
        auto.rig.deliver(request, "s1", "%1").await;
        auto.caught_up().await;
        // The watcher starts a look for the lead and is held at its snapshot.
        armed.store(true, Ordering::SeqCst);
        auto.rig.turn("lead-1").await;
        let held = gate.take().await;
        armed.store(false, Ordering::SeqCst);
        // Behind it: the save turn's end, the handover's end, other traffic.
        auto.rig.report("s1", LifecycleEvent::Idle).await;
        auto.message(&DELIVERY).await;
        auto.reported().await;
        for share in [100, 200] {
            auto.rig.share("lead-1", share).await;
            auto.rig.turn("lead-1").await;
        }
        auto.rig.org.submit(held).unwrap();
        auto.quiet(&[]).await;
        // A turn that is the worker's own and newer: asked again at its end.
        auto.rig.turn("s1").await;
        auto.one_started().await;
        auto.save_requested("worker", &[]).await;
    }
}

// Break caught (review 203, finding 5): the watcher lost registry events
// after a failed save, forgot the idle row with them, and never looked at the
// seat again although it stayed idle above its line. The retry's timer is not
// part of what is forgotten, and it reads the row again when it fires.
#[tokio::test]
async fn a_failed_save_is_asked_again_after_a_minute_although_the_watcher_lost_events() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut rig = Rig::new().await;
    let armed = Arc::new(AtomicBool::new(false));
    let mut gate = rig.gate_request({
        let armed = armed.clone();
        move |r| matches!(r, super::super::Request::Snapshot(_)) && armed.load(Ordering::SeqCst)
    });
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    auto.caught_up().await;
    armed.store(true, Ordering::SeqCst);
    auto.rig.turn("lead-1").await;
    let held = gate.take().await;
    armed.store(false, Ordering::SeqCst);
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.message(&DELIVERY).await;
    auto.reported().await;
    // The watcher's ring overflows while it is held.
    auto.rig.lag_registry().await;
    auto.rig.org.submit(held).unwrap();
    auto.asked_for(after(60)).await;
    auto.quiet(&[]).await;
    auto.set(after(60));
    let (to, body) = auto.message(&[]).await;
    assert_eq!(to, "p/worker");
    assert!(body.starts_with("Handover: "), "{body}");
    let second = auto.until("agent.save_requested").await;
    assert_ne!(second[0].body["message_id"], first.to_string());
}

// Break caught (re-check 213, finding 1): the watcher counted turn ends up to
// its look, and the job from its own later subscription at admission. A turn
// that ended between the two was in neither count, so the failed save turn's
// own end read as a newer turn and the seat was asked again at once.
#[tokio::test]
async fn a_turn_between_the_look_and_admission_does_not_bring_the_retry_forward() {
    let mut auto = Auto::new(ON).await;
    let (reached, release) = auto.rig.recorder.hold_admission();
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    tokio::time::timeout(GUARD, reached).await.unwrap().unwrap();
    auto.one_started().await;
    // A whole turn after the watcher's look and before admission goes on.
    auto.rig.turn("s1").await;
    auto.caught_up().await;
    release.send(()).unwrap();
    fail_a_save(&mut auto, "s1", 1, &[]).await;
    auto.reported().await;
    // The watcher has taken the handover's end: it waits for the minute.
    auto.asked_for(after(60)).await;
    auto.quiet(&[]).await;
    auto.set(after(60));
    auto.save_requested("worker", &[]).await;
}

// Break caught (re-check 213, finding 2): a retry's minute came while the
// seat worked, so its look was left to the turn's end. Registry events were
// then lost, that end with them, and nothing looked at the seat again.
#[tokio::test]
async fn a_retry_whose_minute_came_while_the_seat_worked_survives_lost_events() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut rig = Rig::new().await;
    let armed = Arc::new(AtomicBool::new(false));
    let mut gate = rig.gate_request({
        let armed = armed.clone();
        move |r| matches!(r, super::super::Request::Snapshot(_)) && armed.load(Ordering::SeqCst)
    });
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.admission_timer().await;
    auto.rig.kinds();
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    fail_a_save(&mut auto, "s1", 1, &[]).await;
    auto.asked_for(after(60)).await;
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    auto.quiet(&[]).await;
    // The minute comes while the seat works: the timer seat's wake is the
    // next one asked for, so the retry's own was taken.
    auto.set(after(60));
    auto.asked_for(after(2700)).await;
    // The watcher is held at a look for the lead. Behind it the worker's
    // turn ends, and the ring overflows.
    armed.store(true, Ordering::SeqCst);
    auto.rig.turn("lead-1").await;
    let held = gate.take().await;
    armed.store(false, Ordering::SeqCst);
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.rig.lag_registry().await;
    auto.rig.org.submit(held).unwrap();
    // No clock move and no further event: the seat is idle above its line
    // with its minute over, and it is asked again.
    let (to, body) = auto.message(&[]).await;
    assert_eq!(to, "p/worker");
    assert!(body.starts_with("Handover: "), "{body}");
    auto.until("agent.save_requested").await;
}

// Only service reads of the worker can be held. The real registry samples
// the row before we delay its reply. Updates and both receivers stay live.
struct HeldRow {
    view: Option<SessionView>,
    reply: oneshot::Sender<Option<SessionView>>,
}

impl HeldRow {
    fn release(self) {
        self.reply.send(self.view).unwrap();
    }
}

struct WorkerReads {
    armed: Arc<AtomicBool>,
    reads: mpsc::UnboundedReceiver<HeldRow>,
    proxy: tokio::task::JoinHandle<()>,
}

impl WorkerReads {
    async fn take(&mut self) -> HeldRow {
        tokio::time::timeout(GUARD, self.reads.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn arm(&self, value: bool) {
        self.armed.store(value, Ordering::SeqCst);
    }
}

impl Drop for WorkerReads {
    fn drop(&mut self) {
        self.proxy.abort();
    }
}

async fn with_worker_reads(armed: bool) -> (Rig, WorkerReads) {
    use crate::registry::{RegistryActor, RegistryCommand};
    let (direct, inbox) = mpsc::channel(64);
    let (events, _) = broadcast::channel(64);
    tokio::spawn(RegistryActor::new(inbox, events.clone()).run());
    let real = RegistryHandle::new(direct.clone(), events.clone());
    let mut rig = Rig::with_registry(real.clone()).await;
    let (requests, mut incoming) = mpsc::channel(64);
    rig.service.registry = RegistryHandle::new(requests, events);
    let (observed, reads) = mpsc::unbounded_channel();
    let armed = Arc::new(AtomicBool::new(armed));
    let proxy_armed = armed.clone();
    let proxy = tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            match request {
                RegistryCommand::GetSession {
                    session_id,
                    respond_to,
                } if session_id.as_str() == "s1" && proxy_armed.load(Ordering::SeqCst) => {
                    let view = real.get_session(session_id).await;
                    observed
                        .send(HeldRow {
                            view,
                            reply: respond_to,
                        })
                        .unwrap();
                }
                other => direct.send(other).await.unwrap(),
            }
        }
    });
    (
        rig,
        WorkerReads {
            armed,
            reads,
            proxy,
        },
    )
}

// Re-check 218: a turn starts before the job subscribes but ends after.
// Its end cannot offset the gate enough to admit the failed save's own end.
#[tokio::test]
async fn a_turn_crossing_the_subscription_cut_does_not_unlock_its_own_save_retry() {
    let (rig, mut reads) = with_worker_reads(true).await;
    let (admitting, proceed) = rig.recorder.hold_admission();
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let latest = reads.take().await;
    assert_eq!(latest.view.as_ref().unwrap().status, SessionStatus::Idle);
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    latest.release();
    tokio::time::timeout(GUARD, admitting)
        .await
        .unwrap()
        .unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.one_started().await;
    proceed.send(()).unwrap();
    let first = auto.save_requested("worker", &[]).await;
    let initial = reads.take().await;
    assert_eq!(initial.view.as_ref().unwrap().status, SessionStatus::Idle);
    initial.release();
    auto.rig.deliver(first, "s1", "%1").await;
    let (sampled, release) = hold_sample(&auto.rig.memory("worker"));
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    auto.caught_up().await;
    release.send(()).unwrap();
    let (_, note) = auto.message(&DELIVERY).await;
    assert!(note.ends_with(&attempt(1)));
    auto.reported().await;
    tokio::select! {
        () = auto.asked_for(after(60)) => {},
        immediate = reads.take() => {
            immediate.release();
            let second = auto.save_requested("worker", &[]).await;
            panic!("a second save {second} followed {first} without a newer turn or the minute");
        }
    }
    reads.arm(false);
    auto.quiet(&[]).await;
    auto.set(after(60));
    assert_ne!(auto.save_requested("worker", &[]).await, first);
}

#[tokio::test]
async fn retry_stamp_is_unknown_when_the_save_snapshot_times_out_before_draining_idle() {
    use std::sync::atomic::AtomicUsize;
    let (mut rig, mut reads) = with_worker_reads(true).await;
    let armed = Arc::new(AtomicBool::new(false));
    let seen = AtomicUsize::new(0);
    let mut snapshots = rig.gate_request({
        let armed = armed.clone();
        move |r| {
            armed.load(Ordering::SeqCst)
                && matches!(r, super::super::Request::Snapshot(_))
                && seen.fetch_add(1, Ordering::SeqCst) == 1
        }
    });
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    reads.take().await.release(); // The watcher's admission check.
    let first = auto.save_requested("worker", &[]).await;
    let initial = reads.take().await; // The job has subscribed, but hasn't refreshed.
    reads.arm(false);
    auto.rig.deliver(first, "s1", "%1").await;
    auto.caught_up().await;
    // Freeze the snapshot deadline across the probe's journal I/O. A blocking
    // task inhibits Tokio's auto-advance; real time is only a hang guard.
    let (release_clock, hold) = std::sync::mpsc::channel();
    let clock_hold = tokio::task::spawn_blocking(move || hold.recv_timeout(GUARD));
    tokio::time::pause();
    armed.store(true, Ordering::SeqCst);
    initial.release();
    // First refresh reads delivery and Working. Hold the next snapshot while
    // the watcher sees the save's Idle; the job cannot drain it yet.
    let super::super::Request::Snapshot(mut reply) = snapshots.take().await else {
        panic!("expected snapshot")
    };
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.caught_up().await;
    reads.arm(true);
    assert!(
        !reply.is_closed(),
        "the watcher must see Idle before the snapshot times out"
    );
    release_clock.send(()).unwrap();
    clock_hold.await.unwrap().unwrap();
    tokio::time::timeout(GUARD, reply.closed()).await.unwrap();
    tokio::time::resume();
    let (_, note) = auto.message(&DELIVERY).await;
    assert!(
        note.contains("organisation request timed out") && note.ends_with(&attempt(1)),
        "{note}"
    );
    auto.reported().await;
    tokio::select! {
        () = auto.asked_for(after(60)) => {},
        immediate = reads.take() => {
            reads.arm(false);
            immediate.release();
            let second = auto.save_requested("worker", &[]).await;
            panic!("{second} followed {first} on the same save turn, before the minute");
        }
    }
    reads.arm(false);
    auto.quiet(&[]).await;
    auto.set(after(60));
    assert_ne!(auto.save_requested("worker", &[]).await, first);
}

#[tokio::test]
async fn retry_stamp_from_an_observed_save_allows_a_later_turn_to_retry_before_the_minute() {
    let mut rig = Rig::new().await;
    let mut saved = rig.gate_request(|r| {
        matches!(r, super::super::Request::Execute { command, .. }
            if matches!(command.as_ref(), OrgCommand::Saved { .. }))
    });
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "saved state").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    // Saved is committed, but the job cannot start its clear until we return
    // the reply. The watcher sees a whole *new* turn in the meantime.
    let (reply, committed) = commit_held(&auto.rig.org, saved.take().await).await;
    auto.rig.turn("s1").await;
    auto.caught_up().await;
    reply.send(committed).unwrap();
    let (_, note) = auto
        .message(&[DELIVERY.as_slice(), &["agent.saved"]].concat())
        .await;
    assert!(
        note.contains("superseded: the session worked after it saved")
            && note.ends_with(&attempt(1)),
        "{note}"
    );
    assert_ne!(auto.save_requested("worker", &[]).await, first);
    assert_eq!(auto.clock.now(), t0());
}

#[tokio::test]
async fn stat_error_then_a_later_whole_turn_inside_the_minute() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    // A directory at the memory path is a sample error, not an unchanged file.
    let memory = auto.rig.memory("worker");
    std::fs::create_dir_all(&memory).unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    let (_, note) = auto.message(&DELIVERY).await;
    assert!(
        note.contains("not a regular file") && note.ends_with(&attempt(1)),
        "{note}"
    );
    auto.reported().await;
    auto.asked_for(after(60)).await;
    std::fs::remove_dir(&memory).unwrap();
    auto.quiet(&[]).await;
    // A whole later turn also cannot unlock the retry while the clock is at +0.
    auto.rig.turn("s1").await;
    auto.quiet(&[]).await;
    auto.set(after(60));
    assert_ne!(auto.save_requested("worker", &[]).await, first);
}

// A fully observed timeout may retry at the save turn's own late end: the seat is idle again.
#[tokio::test]
async fn save_deadline_then_the_save_turns_own_late_end() {
    let mut auto = Auto::new(ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    auto.caught_up().await;
    auto.set(after(600));
    let (_, note) = auto.message(&DELIVERY).await;
    assert!(
        note.contains("save turn did not end") && note.ends_with(&attempt(1)),
        "{note}"
    );
    auto.reported().await;
    auto.asked_for(after(660)).await;
    auto.quiet(&[]).await;
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    assert_ne!(auto.save_requested("worker", &[]).await, first);
    assert_eq!(auto.clock.now(), after(600));
}

#[tokio::test]
async fn a_timed_out_revalidation_looks_again_at_the_next_minute() {
    let (mut rig, mut reads) = with_worker_reads(false).await;
    let armed = Arc::new(AtomicBool::new(false));
    let mut hold_look = rig.gate_request({
        let armed = armed.clone();
        move |r| matches!(r, super::super::Request::Snapshot(_)) && armed.load(Ordering::SeqCst)
    });
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    fail_a_save(&mut auto, "s1", 1, &[]).await;
    auto.asked_for(after(60)).await;
    armed.store(true, Ordering::SeqCst);
    auto.rig.turn("lead-1").await;
    let held = hold_look.take().await;
    // Lose the cached worker status but leave its idle row in the registry.
    auto.rig.lag_registry().await;
    auto.rig.org.submit(held).unwrap();
    auto.caught_up().await;
    reads.arm(true);
    auto.set(after(60));
    let mut held = reads.take().await;
    assert_eq!(held.view.as_ref().unwrap().status, SessionStatus::Idle);
    reads.arm(false);
    // The mailbox has supplied the reply to the proxy already. Advance the
    // registry lookup's Tokio budget, not the watcher's own clock.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::timeout(GUARD, held.reply.closed())
        .await
        .unwrap();
    tokio::time::resume();
    assert!(held.reply.send(held.view).is_err());
    auto.asked_for(after(120)).await;
    auto.quiet(&[]).await;

    auto.set(after(120));
    auto.save_requested("worker", &[]).await;
    auto.caught_up().await;
    let state = auto.rig.state().await;
    assert_eq!(
        state
            .messages()
            .filter(|message| {
                message.content.to == Address::Agent(id("worker"))
                    && message.content.body.starts_with("Handover:")
            })
            .count(),
        2
    );
}

// Re-check 218: another seat's queued turn end must be judged before its
// post-turn share, even if the watcher is already starting a handover.
#[tokio::test]
async fn running_another_seat_does_not_edit_a_line_note() {
    let (rig, mut reads) = with_worker_reads(true).await;
    let mut auto = Auto::with_rig(rig, ON).await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    let latest = reads.take().await;
    auto.rig.share("lead-1", 600).await;
    auto.rig.turn("lead-1").await;
    auto.rig.share("lead-1", 700).await;
    reads.arm(false);
    latest.release();
    let note = tokio::time::timeout(GUARD, async {
        loop {
            let event = auto.rig.committed.recv().await.unwrap();
            if event.kind == "msg.sent" && event.body["to"] == "owner" {
                break event.body["body"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(note, line_note("lead", 60));
}

// The incident of 28 Nov 09:20, with both fixes: the save ends, the clear
// waits for the pane its owner looks at, he types, and the save is stale. The
// handover is superseded and the session is asked to save again.
#[tokio::test]
async fn a_superseded_handover_is_followed_by_a_fresh_one_in_that_session() {
    let mut auto = Auto::new(ON).await;
    let (parked, wait_entered) = oneshot::channel();
    *auto.rig.recorder.parked.lock().unwrap() = Some(parked);
    *auto.rig.recorder.blocked.lock().unwrap() = Some("the pane is focused");
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.one_started().await;
    let first = auto.save_requested("worker", &[]).await;
    auto.rig.deliver(first, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "state").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    tokio::time::timeout(GUARD, wait_entered)
        .await
        .unwrap()
        .unwrap();
    // The owner types to the seat: its session works again.
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    assert_eq!(
        auto.message(&[DELIVERY.as_slice(), &["agent.saved"]].concat())
            .await,
        (
            "p/lead".to_owned(),
            format!(
                "automatic handover of p/worker (context 63%, line 60%) did not complete: \
                 saved ({first}); superseded: the session worked after it saved; nothing was \
                 cleared.{}",
                attempt(1)
            )
        )
    );
    assert!(
        auto.rig.cleared.try_recv().is_ok(),
        "the first clear attempt"
    );
    assert!(
        auto.rig.cleared.try_recv().is_err(),
        "a stale save was cleared"
    );
    // His turn ends and he looks elsewhere. The watcher looks at that turn
    // end, or a minute later when the handover's end reached it after it.
    *auto.rig.recorder.blocked.lock().unwrap() = None;
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.set(after(60));
    let second = auto.save_requested("worker", &[]).await;
    assert_ne!(second, first);
    auto.rig.deliver(second, "s1", "%1").await;
    std::fs::write(auto.rig.memory("worker"), "state, again").unwrap();
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    let (_, body) = auto
        .message(&[DELIVERY.as_slice(), &["agent.saved"]].concat())
        .await;
    assert!(
        body.contains(&format!("saved ({second}); clear confirmed;")),
        "{body}"
    );
    assert_eq!(auto.rig.cleared.try_recv().unwrap(), id("worker"));
}

#[tokio::test]
async fn an_over_line_session_with_background_work_is_noted_but_not_handed_over() {
    let mut auto = Auto::new(ON).await;
    // The lead, switched on too, ends a turn at the line with a background
    // task still running: the registry reports the idle row, then the same
    // row with that work on it.
    auto.role("lead", ON);
    auto.rig.share("lead-1", 640).await;
    auto.rig
        .report("lead-1", LifecycleEvent::WorkingStart)
        .await;
    let background = LifecycleContext {
        background_activity: Some(BackgroundActivity {
            running: 1,
            scheduled: 0,
        }),
        ..LifecycleContext::default()
    };
    auto.rig
        .registry
        .apply_lifecycle_event_with_context(
            SessionId::new("lead-1"),
            LifecycleEvent::Idle,
            Harness::Pi,
            None,
            None,
            background,
        )
        .await
        .unwrap();
    let row = auto.rig.registry.get_session(SessionId::new("lead-1"));
    assert_eq!(
        row.await.unwrap().activity_detail.as_deref(),
        Some("1 bg task")
    );
    assert_eq!(
        auto.message(&[]).await,
        ("owner".to_owned(), line_note("lead", 64))
    );
    // Share changes during background work neither repeat the note nor start a handover.
    auto.rig.share("lead-1", 650).await;
    auto.quiet(&[]).await;
    // The background work is over when the lead's next turn ends.
    auto.rig.turn("lead-1").await;
    auto.one_started().await;
    auto.save_requested("lead", &[]).await;
}

#[tokio::test]
async fn a_session_whose_only_turn_was_its_start_is_noted_and_not_handed_over() {
    let mut auto = Auto::new(ON).await;
    let line = auto.send(start_line(&id("worker"))).await;
    auto.confirm(line, "s1", "%1").await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    assert_eq!(
        auto.message(&DELIVERY).await,
        (
            "p/lead".to_owned(),
            format!(
                "{} This session started above its line, so it will not be handed over automatically.",
                line_note("worker", 63)
            )
        )
    );
    auto.quiet(&[]).await;
}

#[tokio::test]
async fn a_session_starting_at_its_line_is_not_handed_over_after_a_second_turn() {
    for keys in [ON, IDLE] {
        let mut auto = Auto::new(keys).await;
        let line = auto.send(start_line(&id("worker"))).await;
        auto.confirm(line, "s1", "%1").await;
        auto.rig.share("s1", 600).await;
        auto.rig.turn("s1").await;
        auto.message(&DELIVERY).await;
        auto.quiet(&[]).await;
        // A worked turn and the idle limit must not re-enable either rule
        // in this session, even when its share moves above the line.
        auto.rig.share("s1", 640).await;
        auto.rig.turn("s1").await;
        auto.caught_up().await;
        auto.set(after(IDLE_LIMIT));
        auto.rig.share("s1", 650).await;
        auto.caught_up().await;
        let asks: Vec<_> = std::iter::from_fn(|| auto.asked.try_recv().ok()).collect();
        assert!(asks.is_empty(), "{keys}: asks: {asks:?}");
        auto.quiet(&[]).await;
    }
}

#[tokio::test]
async fn mail_on_its_way_puts_the_handover_off_until_the_watcher_looks_again() {
    let mut auto = Auto::new(ON).await;
    let mail = auto.mail("worker").await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    // The watcher has looked and asks to be woken a minute later.
    auto.asked_for(after(60)).await;
    auto.quiet(&[]).await;
    // The mail is delivered and starts no turn. Until the minute is over
    // nothing is looked at; then the handover starts.
    auto.confirm(mail, "s1", "%1").await;
    auto.set(after(60));
    auto.save_requested("worker", &DELIVERY).await;
}

#[tokio::test]
async fn a_turn_that_starts_before_the_wake_drops_it() {
    let mut auto = Auto::new(ON).await;
    auto.mail("worker").await;
    auto.rig.share("s1", 630).await;
    auto.rig.turn("s1").await;
    auto.asked_for(after(60)).await;
    // A turn starts and the minute passes while it runs: nothing is due.
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    auto.set(after(60));
    auto.quiet(&[]).await;
    // Its end is a turn end like any other: the mail is still on its way,
    // so the watcher asks for a minute from now.
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.asked_for(after(120)).await;
}

#[tokio::test]
async fn a_session_that_was_removed_is_seen_anew() {
    let mut auto = Auto::new(ON).await;
    // The worker's session is working when its row leaves the registry.
    auto.rig.turn("s1").await;
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    auto.rig
        .registry
        .remove(SessionId::new("s1"))
        .await
        .unwrap();
    // It comes back idle and above the line. No turn was seen to end in it:
    // the status from before the removal is not this row's past.
    auto.rig.bind("worker", "s1", "%1").await;
    auto.rig.share("s1", 640).await;
    auto.quiet(&[]).await;
    // Its next turn end is one.
    auto.rig.turn("s1").await;
    auto.one_started().await;
    auto.save_requested("worker", &[]).await;
}

// The idle rule.

/// `"idle"` on with a one-hour cache and an idle limit of forty-five minutes,
/// so that the time left for the save is not the ten minutes of the line.
const IDLE: &str = "auto_handover = ['idle']\ncache_minutes = 60\nidle_minutes = 45";
const IDLE_LIMIT: i64 = 45 * 60;
const EXPIRY: i64 = 60 * 60;

#[tokio::test]
async fn an_idle_only_seat_above_its_line_is_noted_and_woken_at_its_idle_limit() {
    let mut auto = Auto::new(IDLE).await;
    auto.rig.share("s1", 700).await;
    auto.rig.turn("s1").await;
    assert_eq!(
        auto.message(&[]).await,
        ("p/lead".to_owned(), line_note("worker", 70))
    );
    auto.caught_up().await;
    let asks: Vec<_> = std::iter::from_fn(|| auto.asked.try_recv().ok()).collect();
    assert!(asks.contains(&after(IDLE_LIMIT)), "asks: {asks:?}");
    // A later turn still schedules its limit even though the session was
    // already noted: the once-only note must not swallow the new wake.
    auto.set(after(7));
    auto.rig.turn("s1").await;
    auto.caught_up().await;
    let asks: Vec<_> = std::iter::from_fn(|| auto.asked.try_recv().ok()).collect();
    assert!(asks.contains(&after(IDLE_LIMIT + 7)), "asks: {asks:?}");
    auto.set(after(IDLE_LIMIT + 7));
    auto.asked_for(after(EXPIRY + 7)).await;
    auto.save_requested("worker", &[]).await;
}

#[tokio::test]
async fn an_idle_seat_that_waits_for_nothing_is_asked_to_save_until_its_cache_expires() {
    let mut auto = Auto::new(IDLE).await;
    auto.rig.share("s1", 100).await;
    auto.rig.turn("s1").await;
    // Nothing is due at the turn end: the watcher asks for the idle limit.
    auto.asked_for(after(IDLE_LIMIT)).await;
    auto.quiet(&[]).await;
    auto.set(after(IDLE_LIMIT));
    // The handover may wait for the save until the cache expires, no longer.
    auto.asked_for(after(EXPIRY)).await;
    let request = auto.save_requested("worker", &[]).await;
    // Nobody delivers the request. At the expiry the handover gives up, and
    // the manager is told why it was started.
    auto.set(after(EXPIRY));
    let (to, body) = auto.message(&[]).await;
    assert_eq!(to, "p/lead");
    let start = format!(
        "automatic handover of p/worker (idle 45 min; nothing it waits for comes before its \
         cache expires at 60 min) did not complete: the save request {request} was not \
         delivered to p/worker in 900 s;"
    );
    assert!(body.starts_with(&start), "{body}");
    assert!(
        body.ends_with(&format!("nothing was cleared.{}", attempt(1))),
        "{body}"
    );
    assert!(auto.rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn an_idle_seat_that_waits_for_the_owners_answer_keeps_its_session() {
    let mut auto = Auto::new(IDLE).await;
    auto.rig
        .run(OrgCommand::Decision(DecisionCommand::Request(
            DecisionRequest {
                requester: Address::Agent(id("worker")),
                kind: DecisionKind::Policy,
                title: "Which".into(),
                context: String::new(),
                files: Vec::new(),
                options: vec!["a".into(), "b".into()],
                recommended: Some("a".into()),
                may_be_undone: true,
                changes_intent: true,
                deadline: None,
            },
        )))
        .await;
    auto.rig.turn("s1").await;
    auto.asked_for(after(IDLE_LIMIT)).await;
    auto.set(after(IDLE_LIMIT));
    // The watcher is woken at the limit; a share that moves makes it look
    // once more, in step with the registry. Neither look starts a handover:
    // the owner is taken to be present, so his answer comes in time.
    auto.rig.share("s1", 100).await;
    auto.quiet(&["decision.requested"]).await;
    // The lead waits for nothing: the same look at the limit hands it over.
    auto.role("lead", IDLE);
    auto.rig.turn("lead-1").await;
    auto.set(after(2 * IDLE_LIMIT));
    auto.asked_for(after(IDLE_LIMIT + EXPIRY)).await;
    auto.save_requested("lead", &[]).await;
}

#[tokio::test]
async fn a_new_turn_end_starts_the_idle_wait_again() {
    let mut auto = Auto::new(IDLE).await;
    auto.rig.turn("s1").await;
    auto.asked_for(after(IDLE_LIMIT)).await;
    // A turn runs across the first limit: it is measured from its own end.
    auto.rig.report("s1", LifecycleEvent::WorkingStart).await;
    auto.set(after(IDLE_LIMIT + 7));
    auto.rig.report("s1", LifecycleEvent::Idle).await;
    auto.asked_for(after(2 * IDLE_LIMIT + 7)).await;
    auto.quiet(&[]).await;
}

// A measured input Idle is not a completed turn. Counting it as one lets a
// start-line-only session hand itself over again after every new session.
async fn start_line_auto(keys: &str, harness: Harness) -> Auto {
    let mut auto = Auto::new(keys).await;
    if harness != Harness::Pi {
        auto.rig.registry.remove("s1".into()).await.unwrap();
        let mut row = SessionDomain::new("s1".into(), AgentType::GeneralPurpose, Model::Unknown);
        row.harness = harness;
        row.tmux_pane = Some("%1".into());
        auto.rig.registry.register(row).await.unwrap();
        auto.file(
            "worker",
            &format!(
                "+++\nharness = '{}'\nmanager = 'lead'\n{keys}\n+++\nWork\n",
                harness.short_tag()
            ),
        );
    }
    let line = auto.send(start_line(&id("worker"))).await;
    auto.confirm(line, "s1", "%1").await;
    auto
}

async fn replay_turn(auto: &Auto, frames: Vec<ClientMessage>) {
    use crate::server::{methods::MethodRouter, ConnectionHandler};

    async fn send(peer: &mut BufReader<tokio::io::DuplexStream>, frame: ClientMessage) {
        let line = serde_json::to_string(&frame).unwrap() + "\n";
        peer.get_mut().write_all(line.as_bytes()).await.unwrap();
    }
    async fn receive(peer: &mut BufReader<tokio::io::DuplexStream>) -> DaemonMessage {
        let mut line = String::new();
        assert_ne!(peer.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    tokio::time::timeout(GUARD, async {
        let (ours, peer) = tokio::io::duplex(65536);
        let (read, write) = tokio::io::split(ours);
        let cancel = auto.rig.cancel.child_token();
        let handler = ConnectionHandler::new(
            read,
            write,
            auto.rig.registry.clone(),
            Arc::new(RwLock::new(HashMap::new())),
            1,
            cancel.clone(),
            Arc::new(MethodRouter::default()),
        );
        let task = tokio::spawn(handler.run());
        let mut peer = BufReader::new(peer);
        send(&mut peer, ClientMessage::connect(None)).await;
        assert!(matches!(
            receive(&mut peer).await,
            DaemonMessage::Connected { .. }
        ));
        for frame in frames {
            send(&mut peer, frame).await;
            // The same-stream response fences application, including derived
            // registry entries. No socket polling or readiness delay.
            send(&mut peer, ClientMessage::list_sessions()).await;
            assert!(matches!(
                receive(&mut peer).await,
                DaemonMessage::SessionList { .. }
            ));
        }
        assert_eq!(
            auto.rig
                .registry
                .get_session("s1".into())
                .await
                .unwrap()
                .status,
            SessionStatus::Idle
        );
        cancel.cancel();
        task.await.unwrap();
    })
    .await
    .unwrap();
}

fn pi_turn_frames(share: u64) -> Vec<ClientMessage> {
    // Captured: pi 1.5.2, 2026-11-16, sealed PTY/private-atmd recording proxy.
    // These historical frames include the reverted forwarder's idle snapshot;
    // already installed snapshot-sending forwarders must also remain safe.
    let frames: Vec<Value> =
        include_str!("../../../atm-pi-adapter/tests/fixtures/pi_turn_frames_1.5.2.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|frame| frame["run"] == "input2-skill-only" && frame["case"] == "skill")
            .map(|frame| frame["data"].clone())
            .collect();
    let names: Vec<_> = frames
        .iter()
        .map(|data| data["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "input",
            "agent_start",
            "context",
            "turn_end",
            "agent_settled"
        ]
    );
    assert_eq!(frames.first().unwrap()["payload"]["idle"], true);
    frames
        .into_iter()
        .map(|mut data| {
            // Synthetic: bind the real sequence to this seat and context line.
            data["session_id"] = json!("s1");
            data["tmux_pane"] = json!("%1");
            data.as_object_mut().unwrap().remove("pid");
            if data["event"] == "context" || data["event"] == "turn_end" {
                data["usage"]["contextTokens"] = json!(share * 1_000);
                data["model"]["contextWindow"] = json!(1_000_000);
            }
            ClientMessage::pi_event(data)
        })
        .collect()
}

fn text_only_frames(harness: Harness) -> Vec<ClientMessage> {
    // Captured: Claude Code 2.1.325 and Codex 0.163.0, dates/methods in the
    // respective adapter crate docs. Synthetic: prompt/Stop-only projection,
    // seat attribution, and omission of transcript/cwd paths; no tool or
    // independent WorkingStart is supplied to make the watcher count a turn.
    let (text, session) = match harness {
        Harness::ClaudeCode => (
            include_str!(
                "../../../atm-claude-adapter/tests/fixtures/claude_turn_boundaries_2.1.325.jsonl"
            ),
            "blocked-session",
        ),
        Harness::Codex => (
            include_str!(
                "../../../atm-codex-adapter/tests/fixtures/codex_tui_session_0.163.0.jsonl"
            ),
            "01a16f8c-ffa5-7303-87fa-051477b77d16",
        ),
        _ => panic!("text-only control needs Claude or Codex"),
    };
    let frames: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|data| {
            data["session_id"] == session
                && (data["hook_event_name"] == "UserPromptSubmit"
                    || (data["hook_event_name"] == "Stop" && data["stop_hook_active"] == false))
        })
        .collect();
    let names: Vec<_> = frames
        .iter()
        .map(|data| data["hook_event_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["UserPromptSubmit", "Stop"]);
    frames
        .into_iter()
        .map(|mut data| {
            data["session_id"] = json!("s1");
            data["tmux_pane"] = json!("%1");
            for field in ["pid", "cwd", "transcript_path"] {
                data.as_object_mut().unwrap().remove(field);
            }
            match harness {
                Harness::ClaudeCode => ClientMessage::hook_event(data),
                Harness::Codex => ClientMessage::codex_event(data),
                _ => panic!("text-only control needs Claude or Codex"),
            }
        })
        .collect()
}

async fn only_start_line_is_not_idle_work(auto: &mut Auto) {
    auto.caught_up().await;
    auto.set(after(IDLE_LIMIT));
    auto.caught_up().await;
    let asks: Vec<_> = std::iter::from_fn(|| auto.asked.try_recv().ok()).collect();
    assert!(
        !asks.contains(&after(EXPIRY)),
        "unexpected handover deadline: {asks:?}"
    );
    auto.quiet(&DELIVERY).await;
}

async fn next_turn_enables_idle_handover(auto: &mut Auto, frames: Vec<ClientMessage>) {
    auto.set(after(IDLE_LIMIT + 1));
    replay_turn(auto, frames).await;
    auto.caught_up().await;
    auto.set(after(2 * IDLE_LIMIT + 1));
    auto.asked_for(after(IDLE_LIMIT + EXPIRY + 1)).await;
    auto.save_requested("worker", &[]).await;
}

#[tokio::test]
async fn pi_start_line_context_is_excluded() {
    let mut auto = start_line_auto(ON, Harness::Pi).await;
    replay_turn(&auto, pi_turn_frames(630)).await;
    let (to, body) = auto.message(&DELIVERY).await;
    assert_eq!(to, "p/lead");
    assert!(body.contains("started above its line"), "{body}");
    auto.quiet(&[]).await;
    // Once excluded at its line, later real work must not enable either rule.
    replay_turn(&auto, pi_turn_frames(650)).await;
    auto.set(after(IDLE_LIMIT));
    auto.quiet(&[]).await;
}

#[tokio::test]
async fn pi_start_line_idle_is_not_work() {
    let mut auto = start_line_auto(IDLE, Harness::Pi).await;
    replay_turn(&auto, pi_turn_frames(100)).await;
    only_start_line_is_not_idle_work(&mut auto).await;
    next_turn_enables_idle_handover(&mut auto, pi_turn_frames(100)).await;
}

#[tokio::test]
async fn text_only_start_line_context_is_excluded() {
    for harness in [Harness::ClaudeCode, Harness::Codex] {
        let mut auto = start_line_auto(ON, harness).await;
        auto.rig.share("s1", 630).await;
        replay_turn(&auto, text_only_frames(harness)).await;
        let (to, body) = auto.message(&DELIVERY).await;
        assert_eq!(to, "p/lead");
        assert!(body.contains("started above its line"), "{body}");
        auto.quiet(&[]).await;
    }
}

#[tokio::test]
async fn text_only_start_line_idle_is_not_work() {
    for harness in [Harness::ClaudeCode, Harness::Codex] {
        let mut auto = start_line_auto(IDLE, harness).await;
        auto.rig.share("s1", 100).await;
        replay_turn(&auto, text_only_frames(harness)).await;
        only_start_line_is_not_idle_work(&mut auto).await;
        next_turn_enables_idle_handover(&mut auto, text_only_frames(harness)).await;
    }
}
