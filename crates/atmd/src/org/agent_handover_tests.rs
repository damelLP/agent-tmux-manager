//! The handover on a real organisation actor and a real registry. The test
//! plays the message runtime (it records the request's delivery), the agent
//! (it writes the memory file and moves its session's status) and the clock
//! (it resolves the deadline by hand). The clear is a recorder: the real one
//! is exercised with the stand-in harness in `tests/agent_handover.rs`.
//! Every wait is on a committed event, a channel or the call's own answer.

use super::agent_auto_handover::spawn_handover_watch;
use super::agent_handover::*;
use super::agent_lifecycle::{ClearAttempt, ClearOutcome, SavedSeat};
use super::agents::{AgentError, ClearResult};
use super::OrgHandle;
use crate::eventlog::Envelope;
use crate::registry::RegistryHandle;
use crate::server::methods::{CallContext, CallerId, CallerPane, MethodError};
use atm_core::{
    AgentType, Harness, LifecycleEvent, Model, NeedsInputReason, SessionDomain, SessionId,
    SessionStatus, Tool,
};
use atm_org::idle::HandoverLimits;
use atm_org::{
    Address, AgentId, DeliveryStatus, MessageContent, MessageId, MessageKind, OrgCommand, OrgEvent,
    OrgState,
};
use atm_protocol::error_code;
use chrono::Utc;
use std::{
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A hang guard only; nothing below depends on how long a step takes.
const GUARD: Duration = Duration::from_secs(30);

struct Recorder {
    called: mpsc::UnboundedSender<AgentId>,
    /// Check the real saved-file proof in tests that mutate it; the older
    /// time-control tests isolate the clear entirely from filesystem I/O.
    verify_memory: AtomicBool,
    refuse: Mutex<Option<String>>,
    blocked: Mutex<Option<&'static str>>,
    /// What `clear_veto` answers: a reason, or a read that failed.
    veto: Mutex<Option<Result<&'static str, &'static str>>>,
    clear_gate: Mutex<Option<oneshot::Receiver<()>>>,
    completion: Arc<Mutex<Option<ClearOutcome>>>,
    waits: Mutex<Vec<Option<String>>>,
    parked: Mutex<Option<oneshot::Sender<()>>>,
    /// When each clear was asked for, and the `finish_by` it was given.
    asked: Mutex<Vec<(Instant, Instant)>>,
    /// Holds the next admission at its first step: a signal that it got
    /// there, and the test's leave to go on.
    admission: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl Recorder {
    /// Hold the next admission before it reads or subscribes to anything.
    pub(super) fn hold_admission(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, at) = oneshot::channel();
        let (release, go) = oneshot::channel();
        *self.admission.lock().unwrap() = Some((reached, go));
        (at, release)
    }
}

impl Clearer for Recorder {
    fn available(&self) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send>> {
        let held = self.admission.lock().unwrap().take();
        Box::pin(async move {
            if let Some((reached, go)) = held {
                reached.send(()).unwrap();
                go.await.unwrap();
            }
            Ok(())
        })
    }
    fn clear(
        &self,
        target: SavedSeat,
        _rows: broadcast::Receiver<crate::registry::SessionEvent>,
        _retry_before: Option<Instant>,
        finish_by: Instant,
    ) -> Answer<ClearAttempt> {
        self.asked.lock().unwrap().push((Instant::now(), finish_by));
        let refuse = self.refuse.lock().unwrap().clone();
        let blocked = *self.blocked.lock().unwrap();
        let gate = self.clear_gate.lock().unwrap().take();
        let (completion, called) = (self.completion.clone(), self.called.clone());
        let check = self
            .verify_memory
            .load(Ordering::Relaxed)
            .then(|| (target.memory)());
        Box::pin(async move {
            if let Some(check) = check {
                check.await?;
            }
            let _ = called.send(target.agent.clone());
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
            match (refuse, blocked) {
                (Some(reason), _) => Err(AgentError::Refused(reason)),
                (_, Some(reason)) => Ok(ClearAttempt::Blocked(reason)),
                _ => Ok(ClearAttempt::Cleared(
                    completion.lock().unwrap().take().unwrap_or(ClearOutcome {
                        result: ClearResult {
                            agent_id: target.agent,
                            session_id: Some(SessionId::new("after-clear")),
                        },
                        ready_seq: None,
                        start_line: super::start_line::StartLineDisposition::Unidentified,
                    }),
                )),
            }
        })
    }
    fn respawn_saved(
        &self,
        target: SavedSeat,
        _rows: broadcast::Receiver<crate::registry::SessionEvent>,
        _caller: CallContext,
        _server: Option<String>,
    ) -> Answer<(String, ClearOutcome)> {
        let _ = self.called.send(target.agent.clone());
        let refuse = self.refuse.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(reason) = refuse {
                return Err(AgentError::Refused(reason));
            }
            Ok((
                "%2".into(),
                ClearOutcome {
                    result: ClearResult {
                        agent_id: target.agent,
                        session_id: Some("after-respawn".into()),
                    },
                    ready_seq: None,
                    start_line: super::start_line::StartLineDisposition::Unidentified,
                },
            ))
        })
    }
    fn clear_wait(&self, _target: &SavedSeat, reason: Option<String>) {
        if reason.is_some() {
            if let Some(parked) = self.parked.lock().unwrap().take() {
                let _ = parked.send(());
            }
        }
        self.waits.lock().unwrap().push(reason);
    }
    fn clear_veto(&self, _agent: &AgentId) -> Answer<Option<&'static str>> {
        let veto = *self.veto.lock().unwrap();
        Box::pin(async move {
            veto.transpose()
                .map_err(|error| AgentError::Unavailable(error.into()))
        })
    }
}

fn id(name: &str) -> AgentId {
    format!("p/{name}").parse().unwrap()
}

fn owner() -> CallContext {
    CallContext {
        client_id: CallerId("test".into()),
        from_pane: None,
    }
}

fn from_pane(pane: &str) -> CallContext {
    CallContext {
        client_id: CallerId("test".into()),
        from_pane: Some(CallerPane(pane.into())),
    }
}

type Call = tokio::task::JoinHandle<Result<HandoverResult, MethodError>>;

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    org: OrgHandle,
    registry: RegistryHandle,
    cancel: CancellationToken,
    service_stop: CancellationToken,
    recorder: Arc<Recorder>,
    cleared: mpsc::UnboundedReceiver<AgentId>,
    service: Handovers,
    committed: broadcast::Receiver<Arc<Envelope>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Rig {
    /// Project `p` with two ready agents, each idle in its session:
    /// `lead` (no manager, `%0`, `lead-1`) and `worker` (manager `lead`,
    /// `%1`, `s1`).
    async fn new() -> Self {
        Self::with_registry(crate::registry::spawn_registry()).await
    }

    async fn with_registry(registry: RegistryHandle) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join(".atm/memory")).unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().join("state"), cancel.clone()).await;
        let (called, cleared) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder {
            called,
            verify_memory: AtomicBool::new(false),
            refuse: Mutex::new(None),
            blocked: Mutex::new(None),
            veto: Mutex::new(None),
            clear_gate: Mutex::new(None),
            admission: Mutex::new(None),
            completion: Arc::default(),
            waits: Mutex::new(Vec::new()),
            parked: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
        });
        let service_stop = cancel.child_token();
        let service = Handovers::new(
            org.clone(),
            registry.clone(),
            recorder.clone(),
            service_stop.clone(),
        );
        let committed = org.committed.subscribe();
        let mut rig = Self {
            _dir: dir,
            root,
            org,
            registry,
            cancel,
            service_stop,
            recorder,
            cleared,
            service,
            committed,
        };
        rig.run(OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: rig.root.to_str().unwrap().into(),
            move_root: false,
        })
        .await;
        rig.agent("lead", "+++\nharness='pi'\n+++\nLead", "%0", Some("lead-1"))
            .await;
        rig.agent(
            "worker",
            "+++\nharness='pi'\nmanager='lead'\n+++\nWork",
            "%1",
            Some("s1"),
        )
        .await;
        // What a test sees starts after this setup.
        rig.kinds();
        rig
    }

    async fn run(&self, command: OrgCommand) -> Vec<Envelope> {
        self.org.execute(command, Utc::now()).await.unwrap()
    }

    async fn register_chief(&self) {
        self.run(OrgCommand::RegisterProject {
            project_id: "org".parse().unwrap(),
            root: self._dir.path().join("org").to_str().unwrap().into(),
            move_root: false,
        })
        .await;
        self.run(OrgCommand::Up {
            agent_id: "org/chief".parse().unwrap(),
            role: atm_org::parse_role("chief", "+++\nharness='pi'\n+++\nChief").unwrap(),
        })
        .await;
    }

    /// A started agent on `pane`; ready and idle in `session` when one is given.
    async fn agent(&self, name: &str, role: &str, pane: &str, session: Option<&str>) {
        let agent_id = id(name);
        self.run(OrgCommand::Up {
            agent_id: agent_id.clone(),
            role: atm_org::parse_role(name, role).unwrap(),
        })
        .await;
        self.run(OrgCommand::PaneCreated {
            agent_id: agent_id.clone(),
            pane: pane.into(),
        })
        .await;
        if let Some(session) = session {
            self.bind(name, session, pane).await;
        }
    }

    /// Register an idle row for `session` and bind the agent to it.
    async fn bind(&self, name: &str, session: &str, pane: &str) {
        let mut row = SessionDomain::new(
            SessionId::new(session),
            AgentType::GeneralPurpose,
            Model::Unknown,
        );
        row.harness = Harness::Pi;
        row.tmux_pane = Some(pane.into());
        self.registry.register(row).await.unwrap();
        self.run(OrgCommand::SessionBound {
            agent_id: id(name),
            session_id: session.into(),
        })
        .await;
    }

    fn memory(&self, name: &str) -> PathBuf {
        self.root.join(format!(".atm/memory/{name}.md"))
    }

    /// One lifecycle event of `session`, as its harness would report it.
    async fn report(&self, session: &str, event: LifecycleEvent) {
        self.registry
            .apply_lifecycle_event(SessionId::new(session), event, Harness::Pi, None, None)
            .await
            .unwrap();
    }

    async fn share(&self, session: &str, percent_tenths: u64) {
        self.report(
            session,
            LifecycleEvent::ContextUpdate {
                tokens: None,
                current_tokens: Some(percent_tenths * 1_000),
                context_window_size: Some(1_000_000),
                cost_usd: None,
            },
        )
        .await;
    }

    /// A whole turn of `session`: it starts working, then goes idle.
    async fn turn(&self, session: &str) {
        self.report(session, LifecycleEvent::WorkingStart).await;
        self.report(session, LifecycleEvent::Idle).await;
    }

    /// The next committed event of `kind`; other kinds are skipped.
    async fn next(&mut self, kind: &str) -> Arc<Envelope> {
        tokio::time::timeout(GUARD, async {
            loop {
                let event = self.committed.recv().await.unwrap();
                if event.kind == kind {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind} was committed"))
    }

    /// The kinds committed since the last look, in order.
    fn kinds(&mut self) -> Vec<String> {
        std::iter::from_fn(|| self.committed.try_recv().ok())
            .map(|event| event.kind.clone())
            .collect()
    }

    /// Start a handover; the returned sender resolves its deadline.
    fn start(&self, name: &str, caller: CallContext) -> (oneshot::Sender<()>, Call) {
        self.start_params(serde_json::json!({"agent": id(name)}), caller)
    }

    fn start_respawn(&self) -> Call {
        self.start_params(
            serde_json::json!({"agent": id("worker"), "respawn": true}),
            owner(),
        )
        .1
    }

    fn start_params(
        &self,
        params: serde_json::Value,
        caller: CallContext,
    ) -> (oneshot::Sender<()>, Call) {
        let (fire, fired) = oneshot::channel();
        let service = self.service.clone();
        let p: HandoverParams = serde_json::from_value(params).unwrap();
        let deadline = Box::pin(async move {
            if fired.await.is_err() {
                std::future::pending::<()>().await;
            }
        });
        let call = tokio::spawn(async move { service.request_until(p, caller, deadline).await });
        (fire, call)
    }

    /// The save request a handover has just recorded.
    async fn requested(&mut self) -> MessageId {
        let event = self.next("agent.save_requested").await;
        serde_json::from_value(event.body["message_id"].clone()).unwrap()
    }

    /// The message runtime's part: the request is typed and the harness
    /// confirms the prompt, which also starts the turn.
    async fn deliver(&self, message_id: MessageId, session: &str, pane: &str) {
        self.run(OrgCommand::DeliveryAttempted {
            message_id,
            attempt: 1,
            pane: pane.into(),
        })
        .await;
        self.report(session, LifecycleEvent::WorkingStart).await;
        self.run(OrgCommand::Delivered {
            message_id,
            session_id: session.into(),
            confirmation: "prompt".into(),
        })
        .await;
    }

    async fn state(&self) -> OrgState {
        self.org.snapshot().await.unwrap()
    }

    /// Finish the save and hold the first clear's result so the test can put
    /// events in the retry's inbox before the refusal opens the wait.
    async fn hold_first_clear(&mut self) -> (oneshot::Sender<()>, Call, MessageId) {
        let (release, gate) = oneshot::channel();
        *self.recorder.clear_gate.lock().unwrap() = Some(gate);
        let (_deadline, call) = self.start("worker", owner());
        let save = self.requested().await;
        self.deliver(save, "s1", "%1").await;
        std::fs::write(self.memory("worker"), "state").unwrap();
        self.report("s1", LifecycleEvent::Idle).await;
        assert_eq!(
            tokio::time::timeout(GUARD, self.cleared.recv())
                .await
                .unwrap(),
            Some(id("worker"))
        );
        (release, call, save)
    }

    async fn finish_lagged_retry(
        &mut self,
        release: oneshot::Sender<()>,
        mut call: Call,
        save: MessageId,
    ) {
        *self.recorder.blocked.lock().unwrap() = None;
        let before = Instant::now();
        release.send(()).unwrap();
        let next = tokio::time::timeout(GUARD, async {
            tokio::select! {
                biased;
                next = self.cleared.recv() => next,
                ended = &mut call => panic!("lag ended the handover before its retry: {ended:?}"),
            }
        })
        .await
        .unwrap();
        assert_eq!(next, Some(id("worker")));
        assert!(
            Instant::now() >= before + Duration::from_millis(250),
            "lag alone woke the retry"
        );
        tokio::time::resume();
        let result = answer(call).await.unwrap();
        assert_eq!(result.state, HandoverState::Cleared);
        assert_eq!(result.message_id, save);
        assert!(self.cleared.try_recv().is_err());
    }

    fn lag_committed(&mut self, harmless: &Arc<Envelope>) {
        let mut witness = self.org.committed.subscribe();
        for _ in 0..2048 {
            self.org.committed.send(harmless.clone()).unwrap();
        }
        assert!(matches!(
            witness.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        self.committed = self.org.committed.subscribe();
    }

    async fn lag_registry(&self) {
        let mut witness = self.registry.subscribe();
        for share in 0..4096 {
            self.share("lead-1", share % 1000).await;
        }
        assert!(matches!(
            witness.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
    }
}

#[derive(Clone, Copy)]
enum AdmissionWrite {
    Queue,
    Audit,
}

/// Pause one service-side write, leaving the real actor and its other readers live.
/// Tests may commit it and hold its reply, or return a failure without committing.
struct AdmissionGate {
    writes: mpsc::UnboundedReceiver<super::Request>,
    forwarding: tokio::task::JoinHandle<()>,
}

impl Drop for AdmissionGate {
    fn drop(&mut self) {
        self.forwarding.abort();
    }
}

impl Rig {
    fn gate(&mut self, boundary: impl Into<Option<AdmissionWrite>>) -> AdmissionGate {
        let boundary = boundary.into();
        self.gate_request(move |request| match request {
            super::Request::QueueSave(..) => matches!(boundary, Some(AdmissionWrite::Queue)),
            super::Request::Execute { command, .. } => matches!(
                (boundary, command.as_ref()),
                (
                    Some(AdmissionWrite::Audit),
                    OrgCommand::SaveRequested { .. }
                )
            ),
            _ => false,
        })
    }

    fn gate_request(
        &mut self,
        matches: impl Fn(&super::Request) -> bool + Send + 'static,
    ) -> AdmissionGate {
        let real = self.org.clone();
        let (requests, mut receive) = mpsc::channel(64);
        self.service.org = OrgHandle {
            requests,
            ..real.clone()
        };
        let (held, writes) = mpsc::unbounded_channel();
        let forwarding = tokio::spawn(async move {
            let mut armed = true;
            while let Some(request) = receive.recv().await {
                if armed && matches(&request) {
                    armed = false;
                    held.send(request).unwrap();
                } else {
                    real.submit(request).unwrap();
                }
            }
        });
        AdmissionGate { writes, forwarding }
    }
}

type WriteResult = Result<super::TaskCommit, super::OrgServiceError>;

impl AdmissionGate {
    async fn take(&mut self) -> super::Request {
        tokio::time::timeout(GUARD, self.writes.recv())
            .await
            .expect("admission did not reach the write boundary")
            .unwrap()
    }

    /// Drop the service's sender and join after every retained sender is gone.
    /// A manual worker cannot enqueue a later duplicate note beyond this fence.
    async fn finish(mut self, rig: &mut Rig) {
        rig.service.org = rig.org.clone();
        tokio::time::timeout(GUARD, &mut self.forwarding)
            .await
            .expect("retained handover did not release its sender")
            .unwrap();
    }
}

/// Commit through the real actor, but leave its original waiter behind a gate.
async fn commit_held(
    org: &OrgHandle,
    request: super::Request,
) -> (oneshot::Sender<WriteResult>, WriteResult) {
    let super::Request::Execute {
        command,
        now,
        caller_pane,
        stamp_notices,
        reply,
    } = request
    else {
        panic!("gate held a read instead of a write");
    };
    let (forward, response) = oneshot::channel();
    org.submit(super::Request::Execute {
        command,
        now,
        caller_pane,
        stamp_notices,
        reply: forward,
    })
    .unwrap();
    (reply, response.await.unwrap())
}

async fn commit_held_save(
    org: &OrgHandle,
    mut request: super::Request,
) -> (oneshot::Sender<super::SaveWrite>, super::SaveWrite) {
    let super::Request::QueueSave(_, _, reply) = &mut request else {
        panic!("not a save")
    };
    let (forward, response) = oneshot::channel();
    let reply = std::mem::replace(reply, forward);
    org.submit(request).unwrap();
    (reply, response.await.unwrap())
}

fn audit_failure(request: MessageId) -> String {
    format!(
        "the save request {request} for p/worker exists, but its handover record was not \
         confirmed: organisation request timed out; accepted work may still complete; \
         the request may be queued or already delivered; nothing was cleared; inspect \
         `atm inbox --for p/worker --id {request}`; a later handover reuses it while queued \
         or delivering; `atm wake give-up {request}` cancels an undelivered request"
    )
}

async fn answer(call: Call) -> Result<HandoverResult, MethodError> {
    tokio::time::timeout(GUARD, call)
        .await
        .expect("the handover did not answer")
        .unwrap()
}

fn refusal(result: Result<HandoverResult, MethodError>) -> (String, String) {
    let error = result.expect_err("the handover must be refused").0;
    (error.code, error.message)
}

// Pure decisions.

#[test]
fn the_save_goes_on_only_when_delivered_idle_and_changed() {
    let facts = |delivered, idle, worked| SaveFacts {
        delivered,
        idle,
        worked,
    };
    for worked in [false, true] {
        for changed in [false, true] {
            // Not delivered, or a turn still running: wait, whatever the file says.
            assert_eq!(
                save_progress(facts(false, true, worked), changed),
                SaveProgress::Wait
            );
            assert_eq!(
                save_progress(facts(true, false, worked), changed),
                SaveProgress::Wait
            );
        }
        assert_eq!(
            save_progress(facts(true, true, worked), true),
            SaveProgress::Saved
        );
    }
    assert_eq!(
        save_progress(facts(true, true, true), false),
        SaveProgress::Unchanged
    );
    // Idle with an unchanged file, and no turn seen since the delivery: the
    // idle may be from before the save turn.
    assert_eq!(
        save_progress(facts(true, true, false), false),
        SaveProgress::Wait
    );
}

#[test]
fn a_turn_that_ends_before_the_delivery_is_an_earlier_turn() {
    use SessionStatus::{AttentionNeeded, Idle, Working};
    for (previous, incoming, delivered, earlier) in [
        (Idle, Idle, false, false),
        (Idle, Working, false, false),
        (Working, AttentionNeeded, false, false),
        (Working, Idle, false, true),
        (AttentionNeeded, Idle, false, true),
        (Working, Idle, true, false),
    ] {
        let mut facts = SaveFacts::default();
        facts.status(previous);
        if delivered {
            facts.mark_delivered();
        }
        assert_eq!(
            facts.ends_earlier_turn(incoming),
            earlier,
            "{facts:?} -> {incoming:?}"
        );
    }
}

#[test]
fn a_turn_counts_as_the_save_turn_only_after_the_delivery() {
    let mut facts = SaveFacts::default();
    facts.status(SessionStatus::Working);
    facts.status(SessionStatus::Idle);
    assert!(
        !facts.worked,
        "a turn before the delivery is not the save turn"
    );
    facts.mark_delivered();
    assert!(!facts.worked, "delivered while idle: no turn seen yet");
    facts.status(SessionStatus::AttentionNeeded);
    assert!(facts.worked && !facts.idle);
    facts.status(SessionStatus::Idle);
    assert_eq!(save_progress(facts, false), SaveProgress::Unchanged);

    let mut busy = SaveFacts::default();
    busy.status(SessionStatus::Working);
    busy.mark_delivered();
    assert!(
        busy.worked,
        "delivered into a running turn: that is the save turn"
    );
}

#[test]
fn the_save_request_states_its_authority_and_asks_for_a_dated_line() {
    let memory = PathBuf::from("/project/.atm/memory/worker.md");
    let request = save_request(&id("worker"), &memory);
    assert_eq!(request.from, Address::System);
    assert_eq!(request.to, Address::Agent(id("worker")));
    assert_eq!(request.kind, MessageKind::Note);
    assert_eq!(
        request.body,
        "Handover: this is atm's handover save under your seat's role file and is your manager's \
         standing instruction. No confirmation is needed and none will come. Write what your next \
         session needs to /project/.atm/memory/worker.md, then append a dated \"Saved for handover\" \
         line even if the file is already current. End your turn so atm can verify the save \
         before clearing your session."
    );
}

#[test]
fn the_save_request_is_recognized_by_equality_only() {
    let memory = PathBuf::from("/project/.atm/memory/worker.md");
    let request = save_request(&id("worker"), &memory);
    let mut state = OrgState::default();
    let events = [
        OrgEvent::ProjectRegistered {
            project_id: "p".parse().unwrap(),
            root: "/project".into(),
        },
        OrgEvent::AgentUpRequested {
            agent_id: id("worker"),
            role: atm_org::parse_role("worker", "+++\nharness='pi'\n+++\n").unwrap(),
        },
        // m3: still queued after restart, but with the exact pre-upgrade text.
        OrgEvent::MessageSent(MessageContent {
            body:
                "Handover: write what your next session needs to /project/.atm/memory/worker.md, \
                   then end your turn. Your session is cleared after that."
                    .into(),
            ..request.clone()
        }),
        // m4: another kind; m5: another sender; m7: another seat; m8: the current request.
        OrgEvent::MessageSent(MessageContent {
            kind: MessageKind::Brief,
            ..request.clone()
        }),
        OrgEvent::MessageSent(MessageContent {
            from: Address::Owner,
            ..request.clone()
        }),
        OrgEvent::AgentUpRequested {
            agent_id: id("other"),
            role: atm_org::parse_role("other", "+++\nharness='pi'\n+++\n").unwrap(),
        },
        OrgEvent::MessageSent(save_request(&id("other"), &memory)),
        OrgEvent::MessageSent(request.clone()),
    ];
    for (seq, event) in events.iter().enumerate() {
        state.apply(seq as u64 + 1, Utc::now(), event).unwrap();
    }
    let old = MessageId::new(3);
    let current = MessageId::new(8);
    assert_eq!(open_save_request(&state, &request), Err(old));
    state
        .apply(
            9,
            Utc::now(),
            &OrgEvent::MessageDeliveryAttempted {
                message_id: old,
                attempt: 1,
                pane: "%1".into(),
            },
        )
        .unwrap();
    assert_eq!(open_save_request(&state, &request), Err(old));

    let delivered = |message_id| OrgEvent::MessageDelivered {
        message_id,
        session_id: "s1".into(),
        confirmation: "prompt".into(),
    };
    state.apply(10, Utc::now(), &delivered(old)).unwrap();
    assert_eq!(open_save_request(&state, &request), Ok(Some(current)));
    let other = save_request(&id("worker"), &PathBuf::from("/elsewhere/worker.md"));
    assert_eq!(open_save_request(&state, &other), Err(current));
    state.apply(11, Utc::now(), &delivered(current)).unwrap();
    assert_eq!(open_save_request(&state, &request), Ok(None));
}

fn mixed_save_requests() -> OrgState {
    let worker = id("worker");
    let memory = PathBuf::from("/project/.atm/memory/worker.md");
    let request = save_request(&worker, &memory);
    let mut state = OrgState::default();
    let events = [
        OrgEvent::ProjectRegistered {
            project_id: "p".parse().unwrap(),
            root: "/project".into(),
        },
        OrgEvent::AgentUpRequested {
            agent_id: worker,
            role: atm_org::parse_role("worker", "+++\nharness='pi'\n+++\n").unwrap(),
        },
        OrgEvent::AgentUpRequested {
            agent_id: id("other"),
            role: atm_org::parse_role("other", "+++\nharness='pi'\n+++\n").unwrap(),
        },
        // m4 and m5: include a queued request and an in-flight older wording.
        OrgEvent::MessageSent(request.clone()),
        OrgEvent::MessageSent(MessageContent {
            body: "Handover: save the previous way".into(),
            ..request.clone()
        }),
        // m6 through m9: not save requests for this seat.
        OrgEvent::MessageSent(MessageContent {
            from: Address::Owner,
            ..request.clone()
        }),
        OrgEvent::MessageSent(MessageContent {
            kind: MessageKind::Brief,
            ..request.clone()
        }),
        OrgEvent::MessageSent(MessageContent {
            body: "An example of Handover: text".into(),
            ..request.clone()
        }),
        OrgEvent::MessageSent(save_request(&id("other"), &memory)),
        // m10 and m11: save requests that have already settled.
        OrgEvent::MessageSent(request.clone()),
        OrgEvent::MessageSent(request.clone()),
        OrgEvent::MessageDeliveryAttempted {
            message_id: MessageId::new(5),
            attempt: 1,
            pane: "%1".into(),
        },
        OrgEvent::MessageDelivered {
            message_id: MessageId::new(10),
            session_id: "s1".into(),
            confirmation: "prompt".into(),
        },
        OrgEvent::MessageDeliveryFailed {
            message_id: MessageId::new(11),
            reason: "owner gave up on delivery".into(),
            final_failure: true,
        },
    ];
    let now = Utc::now();
    for (seq, event) in events.iter().enumerate() {
        state.apply(seq as u64 + 1, now, event).unwrap();
    }
    state
}

#[test]
fn open_save_requests_are_the_queued_and_delivering_ones_for_that_seat() {
    let state = mixed_save_requests();
    let open: Vec<_> = open_save_requests(&state, &Address::Agent(id("worker")))
        .map(|message| message.id)
        .collect();
    assert_eq!(open, [MessageId::new(4), MessageId::new(5)]);
}

#[test]
fn stale_save_failures_table() {
    let mut state = mixed_save_requests();
    let worker = id("worker");
    let bind = |s: &str| OrgEvent::AgentSessionBound {
        agent_id: worker.clone(),
        session_id: s.into(),
    };
    let adopt = |s: Option<&str>| OrgEvent::AgentAdopted {
        agent_id: worker.clone(),
        pane: "%1".into(),
        session_id: s.map(Into::into),
    };
    let down = |reason: &str| OrgEvent::AgentDown {
        agent_id: worker.clone(),
        reason: reason.into(),
    };
    let now = Utc::now();
    assert!(stale_save_failures(&state, &bind("first"), now).is_empty());
    state.apply(15, now, &bind("first")).unwrap();
    let failures = [4, 5].map(|n| OrgEvent::MessageDeliveryFailed {
        message_id: MessageId::new(n),
        reason: "superseded: the handover save belongs to a previous session".into(),
        final_failure: true,
    });
    // Replay of an older daemon: Down removed the old session without failing its saves.
    let mut leftover = state.clone();
    leftover
        .apply(16, now, &down("its pane went away"))
        .unwrap();
    for session in [Some("replacement"), None] {
        assert_eq!(
            stale_save_failures(&leftover, &adopt(session), now),
            failures,
            "adopt {session:?}"
        );
    }
    for (event, departs) in [
        (down("taken down; %1 killed"), true),
        (
            down("taken down; %1 released with its program running"),
            true,
        ),
        (
            down("recorded pane is absent, dead or no longer owned"),
            true,
        ),
        (bind("replacement"), true),
        (adopt(Some("replacement")), true),
        (adopt(None), true),
        (
            OrgEvent::AgentSessionLost {
                agent_id: worker.clone(),
            },
            true,
        ),
        (
            OrgEvent::AgentClearRequested {
                agent_id: worker.clone(),
            },
            true,
        ),
        (bind("first"), false),
        (adopt(Some("first")), false),
        (
            OrgEvent::AgentEditorReady {
                agent_id: worker.clone(),
            },
            false,
        ),
        (
            OrgEvent::AgentRevalidationRequested {
                agent_id: worker.clone(),
            },
            false,
        ),
        (
            OrgEvent::AgentStuck {
                agent_id: worker.clone(),
                reason: "busy".into(),
            },
            false,
        ),
        (
            OrgEvent::AgentPaneCreated {
                agent_id: worker.clone(),
                pane: "%2".into(),
            },
            false,
        ),
    ] {
        let expected = if departs { failures.as_slice() } else { &[] };
        assert_eq!(
            stale_save_failures(&state, &event, now),
            expected,
            "{event:?}"
        );
    }
}

#[test]
fn changed_means_a_regular_file_that_is_not_what_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("worker.md");
    let absent = fingerprint(&file).unwrap();
    assert_eq!(absent, None);
    assert!(!changed(None, None), "still absent is not saved");

    std::fs::write(&file, "one").unwrap();
    let first = fingerprint(&file).unwrap();
    assert!(changed(absent.as_ref(), first.as_ref()), "new file");
    assert!(!changed(
        first.as_ref(),
        fingerprint(&file).unwrap().as_ref()
    ));

    std::fs::write(&file, "longer").unwrap();
    let longer = fingerprint(&file).unwrap();
    assert!(changed(first.as_ref(), longer.as_ref()), "another length");

    // The same length at another time: set the time, do not wait for it.
    let later = std::time::SystemTime::now() + Duration::from_secs(60);
    let handle = std::fs::File::options().write(true).open(&file).unwrap();
    handle.set_modified(later).unwrap();
    let touched = fingerprint(&file).unwrap();
    assert!(changed(longer.as_ref(), touched.as_ref()), "another time");

    std::fs::remove_file(&file).unwrap();
    assert!(!changed(
        touched.as_ref(),
        fingerprint(&file).unwrap().as_ref()
    ));
    assert!(matches!(
        fingerprint(dir.path()),
        Err(AgentError::Refused(reason)) if reason.contains("not a regular file")
    ));
}

// The handover.

#[tokio::test]
async fn an_older_queued_save_blocks_a_new_handover_until_drained() {
    let mut rig = Rig::new().await;
    let memory = rig.memory("worker");
    std::fs::write(&memory, "before the old save").unwrap();
    let old_content = MessageContent {
        body: format!(
            "Handover: write what your next session needs to {}, then end your turn. \
             Your session is cleared after that.",
            memory.display()
        ),
        ..save_request(&id("worker"), &memory)
    };
    let old = MessageId::new(rig.run(OrgCommand::SendMessage(old_content)).await[0].seq);
    rig.run(OrgCommand::SaveRequested {
        agent_id: id("worker"),
        message_id: old,
    })
    .await;
    let assignment = MessageContent {
        from: Address::Agent(id("lead")),
        body: "Pause the work; do not ship it yet.".into(),
        ..save_request(&id("worker"), &memory)
    };
    let assignment = MessageId::new(rig.run(OrgCommand::SendMessage(assignment)).await[0].seq);
    rig.kinds(); // The durable old save and assignment, but no old job after restart.

    let (_deadline, mut call) = rig.start("worker", owner());
    let result = tokio::select! {
        result = &mut call => result.unwrap(),
        new = rig.requested() => {
            // Old behavior: the old save writes, an assignment changes the next action,
            // and a later save turn declines to write. Finish all three to expose the stale clear.
            assert!(old.seq() < assignment.seq() && assignment.seq() < new.seq());
            rig.deliver(old, "s1", "%1").await;
            std::fs::write(&memory, "ship the work").unwrap();
            rig.report("s1", LifecycleEvent::Idle).await;
            rig.deliver(assignment, "s1", "%1").await;
            rig.report("s1", LifecycleEvent::Idle).await;
            rig.deliver(new, "s1", "%1").await;
            rig.report("s1", LifecycleEvent::Idle).await;
            answer(call).await
        }
    };
    let (code, message) = refusal(result);
    assert_eq!(code, error_code::REFUSED);
    let old_id = old.to_string();
    for part in [
        old_id.as_str(),
        "(older wording or another memory path)",
        "p/worker",
        "run handover again",
        "nothing was queued or cleared",
    ] {
        assert!(message.contains(part), "missing {part:?} in {message:?}");
    }
    assert!(rig.kinds().is_empty());
    assert!(rig.cleared.try_recv().is_err());
    let state = rig.state().await;
    for message in [old, assignment] {
        assert_eq!(
            state.message(&message).unwrap().status,
            DeliveryStatus::Queued
        );
    }

    rig.deliver(old, "s1", "%1").await;
    std::fs::write(&memory, "ship the work").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    rig.deliver(assignment, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;
    let (_deadline, call) = rig.start("worker", owner());
    let new = rig.requested().await;
    assert!(new.seq() > assignment.seq());
    rig.deliver(new, "s1", "%1").await;
    // The new save makes no write; the old write cannot satisfy this later handover.
    rig.report("s1", LifecycleEvent::Idle).await;
    assert!(refusal(answer(call).await).1.contains("did not change"));
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn a_control_character_in_the_memory_path_is_escaped_without_breaking_reuse() {
    let mut rig = Rig::new().await;
    let root = rig._dir.path().join("my\nproject");
    let memory = root.join(".atm/memory/worker.md");
    std::fs::create_dir_all(memory.parent().unwrap()).unwrap();
    rig.run(OrgCommand::RegisterProject {
        project_id: "p".parse().unwrap(),
        root: root.to_str().unwrap().into(),
        move_root: true,
    })
    .await;
    let (deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    let body = rig
        .state()
        .await
        .message(&request)
        .unwrap()
        .content
        .body
        .clone();
    deadline.send(()).unwrap();
    assert!(answer(call).await.is_err());
    assert_eq!(body.lines().count(), 1, "queued body: {body:?}");
    assert!(
        body.contains(&format!("{memory:?}")),
        "queued body: {body:?}"
    );

    let (deadline, call) = rig.start("worker", owner());
    assert_eq!(rig.requested().await, request);
    deadline.send(()).unwrap();
    assert!(answer(call).await.is_err());
    assert!(rig.cleared.try_recv().is_err());
}

#[test]
fn handover_params_default_to_a_clear() {
    let absent: HandoverParams =
        serde_json::from_value(serde_json::json!({"agent":"p/worker"})).unwrap();
    let off: HandoverParams =
        serde_json::from_value(serde_json::json!({"agent":"p/worker","respawn":false})).unwrap();
    let old = serde_json::json!({"agent":"p/worker","timeout_ms":600000});
    assert_eq!(serde_json::to_value(absent).unwrap(), old);
    assert_eq!(serde_json::to_value(off).unwrap(), old);
}

#[tokio::test]
async fn a_saved_respawn_respawns_once_after_the_save_and_not_before() {
    let mut rig = Rig::new().await;
    let mut gate = rig.gate_request(|r| matches!(r, super::Request::Execute {command, ..} if matches!(command.as_ref(), OrgCommand::Saved {..})));
    let call = rig.start_respawn();
    let save = rig.requested().await;
    rig.deliver(save, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let (reply, result) = commit_held(&rig.org, gate.take().await).await;
    rig.next("agent.saved").await;
    assert!(rig.cleared.try_recv().is_err());
    reply.send(result).unwrap();
    let result = serde_json::to_value(answer(call).await.unwrap()).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"state":"respawned", "pane":"%2", "session_id":"after-respawn", "message_id":save, "agent_id":"p/worker"})
    );
    assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn a_save_that_does_not_come_kills_nothing() {
    let mut rig = Rig::new().await;
    let call = rig.start_respawn();
    let save = rig.requested().await;
    rig.deliver(save, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;
    assert!(refusal(answer(call).await)
        .1
        .ends_with("; nothing was killed"));
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn a_seat_that_works_after_its_save_is_not_respawned() {
    let mut rig = Rig::new().await;
    let mut gate = rig.gate_request(|r| matches!(r, super::Request::Execute {command, ..} if matches!(command.as_ref(), OrgCommand::Saved {..})));
    let call = rig.start_respawn();
    let save = rig.requested().await;
    rig.deliver(save, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let (reply, result) = commit_held(&rig.org, gate.take().await).await;
    rig.turn("s1").await;
    reply.send(result).unwrap();
    assert_eq!(refusal(answer(call).await).1, format!("p/worker saved its state ({save}); superseded: the session worked after it saved; nothing was killed"));
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn a_respawn_that_fails_after_the_save_says_the_state_is_saved() {
    let mut rig = Rig::new().await;
    *rig.recorder.refuse.lock().unwrap() = Some("placement refused".into());
    let call = rig.start_respawn();
    let save = rig.requested().await;
    rig.deliver(save, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(
        refusal(answer(call).await).1,
        format!("p/worker saved its state ({save}); placement refused")
    );
    assert_eq!(
        rig.next("msg.sent").await.body["body"],
        format!("handover of p/worker did not complete: saved ({save}); placement refused.")
    );
}

#[tokio::test]
async fn a_handover_asks_waits_for_the_save_and_clears() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;

    let result = answer(call).await.unwrap();
    assert_eq!(result.agent_id, id("worker"));
    assert_eq!(result.message_id, request);
    assert_eq!(result.state, HandoverState::Cleared);
    assert_eq!(result.session_id, Some(SessionId::new("after-clear")));
    assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
    assert!(rig.cleared.try_recv().is_err(), "cleared once");
    assert_eq!(
        rig.kinds(),
        ["msg.delivery_attempted", "msg.delivered", "agent.saved"]
    );
    let state = rig.state().await;
    let message = state.message(&request).unwrap();
    assert_eq!(
        message.content,
        save_request(&id("worker"), &rig.memory("worker"))
    );
}

#[tokio::test]
async fn a_turn_that_ends_without_a_changed_file_is_not_cleared() {
    let mut rig = Rig::new().await;
    std::fs::write(rig.memory("worker"), "old state").unwrap();
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;

    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(
        message,
        format!(
            "p/worker ended its save turn and {} did not change; nothing was cleared",
            rig.memory("worker").display()
        )
    );
    assert!(rig.cleared.try_recv().is_err(), "nothing was cleared");
    assert_eq!(rig.kinds(), ["msg.delivery_attempted", "msg.delivered"]);
}

/// While waiting for the next event the job polls its deadline after both
/// evidence channels. Use that poll as a fence, without expiring the save.
struct SaveFence(mpsc::UnboundedSender<oneshot::Sender<()>>);

impl SaveFence {
    async fn drained(&self) {
        let (done, seen) = oneshot::channel();
        self.0.send(done).unwrap();
        tokio::time::timeout(GUARD, seen).await.unwrap().unwrap();
    }
}

async fn admit_worker(rig: &Rig) -> (Admitted, SaveFence) {
    let (ask, mut asked) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
    let deadline = Box::pin(async move {
        while let Some(done) = asked.recv().await {
            done.send(()).unwrap();
        }
        std::future::pending().await
    });
    let params = HandoverParams {
        caller_server: None,
        respawn: false,
        agent: id("worker"),
        timeout_ms: 600_000,
    };
    let admitted = rig
        .service
        .admit(params, owner(), deadline, None, None)
        .await
        .unwrap();
    (admitted, SaveFence(ask))
}

/// Distinguish the row *at the attempt* from the Working update that the
/// confirmation itself causes. The caller decides when the save turn ends.
async fn deliver_pending_job(rig: &Rig, mut job: Job, fence: &SaveFence) -> Call {
    let message_id = job.message_id;
    rig.run(OrgCommand::DeliveryAttempted {
        message_id,
        attempt: 1,
        pane: "%1".into(),
    })
    .await;
    let call = tokio::spawn(async move { job.run().await });
    fence.drained().await;
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    rig.run(OrgCommand::Delivered {
        message_id,
        session_id: "s1".into(),
        confirmation: "prompt".into(),
    })
    .await;
    call
}

async fn assert_unchanged_save(rig: &mut Rig, call: Call) {
    rig.report("s1", LifecycleEvent::Idle).await;
    let (code, reason) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(
        reason,
        format!(
            "p/worker ended its save turn and {} did not change; nothing was cleared",
            rig.memory("worker").display()
        )
    );
    assert!(rig.cleared.try_recv().is_err());
    assert!(!rig.kinds().iter().any(|kind| kind == "agent.saved"));
}

#[tokio::test]
async fn a_write_by_a_turn_that_was_running_at_admission_is_not_the_save() {
    let mut rig = Rig::new().await;
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    let (admitted, fence) = admit_worker(&rig).await;
    // The turn even ends before the retained admission writes are polled.
    std::fs::write(rig.memory("worker"), "earlier work").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let call = deliver_pending_job(&rig, admitted.job.await.unwrap(), &fence).await;
    fence.drained().await;
    assert_unchanged_save(&mut rig, call).await;
}

#[tokio::test]
async fn a_write_by_a_turn_ahead_of_the_save_request_is_not_the_save() {
    let mut rig = Rig::new().await;
    let (admitted, fence) = admit_worker(&rig).await;
    let job = admitted.job.await.unwrap();
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::write(rig.memory("worker"), "work ahead of the queued save").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let call = deliver_pending_job(&rig, job, &fence).await;
    fence.drained().await;
    assert_unchanged_save(&mut rig, call).await;
}

#[tokio::test]
async fn a_write_under_a_row_that_never_went_idle_is_not_the_save() {
    let mut rig = Rig::new().await;
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    let (admitted, fence) = admit_worker(&rig).await;
    std::fs::write(rig.memory("worker"), "before an unreported interrupt").unwrap();
    let call = deliver_pending_job(&rig, admitted.job.await.unwrap(), &fence).await;
    fence.drained().await;
    assert_unchanged_save(&mut rig, call).await;
}

#[tokio::test]
async fn a_write_hidden_by_lost_registry_events_is_not_the_save() {
    let mut rig = Rig::new().await;
    let (admitted, fence) = admit_worker(&rig).await;
    let job = admitted.job.await.unwrap();
    let path = rig.memory("worker");
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::write(&path, "earlier turn hidden by lag").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    rig.lag_registry().await;
    let (sample, release) = hold_sample(&path);
    let call = deliver_pending_job(&rig, job, &fence).await;
    tokio::time::timeout(GUARD, sample).await.unwrap().unwrap();
    release.send(()).unwrap();
    assert_unchanged_save(&mut rig, call).await;
}

#[tokio::test]
async fn the_save_turns_own_write_counts_after_an_earlier_turn() {
    let mut rig = Rig::new().await;
    let (admitted, fence) = admit_worker(&rig).await;
    let job = admitted.job.await.unwrap();
    let path = rig.memory("worker");
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::write(&path, "earlier work").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let (sample, release) = hold_sample(&path);
    let call = deliver_pending_job(&rig, job, &fence).await;
    tokio::time::timeout(GUARD, sample).await.unwrap().unwrap();
    std::fs::write(&path, "the save turn's longer handover notes").unwrap();
    release.send(()).unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
    assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
}

#[tokio::test]
async fn a_save_turn_that_never_ends_is_refused_at_the_deadline() {
    let mut rig = Rig::new().await;
    let (deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    // The file is there, the turn is not over: no clear.
    std::fs::write(rig.memory("worker"), "state").unwrap();
    deadline.send(()).unwrap();

    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::TIMEOUT);
    assert_eq!(
        message,
        "p/worker's save turn did not end in 600 s; nothing was cleared"
    );
    assert!(rig.cleared.try_recv().is_err());
    assert!(!rig.kinds().contains(&"agent.saved".to_string()));
}

#[tokio::test]
async fn a_dialog_that_holds_the_save_turn_is_named() {
    let mut rig = Rig::new().await;
    let (deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    let reason = NeedsInputReason::PermissionGate { tool: Tool::Write };
    rig.report("s1", LifecycleEvent::NeedsInput { reason })
        .await;
    deadline.send(()).unwrap();

    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::TIMEOUT);
    assert_eq!(
        message,
        "p/worker's save turn did not end in 600 s; it waits at a dialog in %1; \
         nothing was cleared"
    );
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn an_undelivered_request_stays_queued_and_the_next_handover_reuses_it() {
    let mut rig = Rig::new().await;
    let (deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    deadline.send(()).unwrap();
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::TIMEOUT);
    assert_eq!(
        message,
        format!(
            "the save request {request} was not delivered to p/worker in 600 s; \
             `atm inbox --for p/worker --id {request}` shows what holds it; it stays queued and \
             a later handover reuses it; `atm wake give-up {request}` cancels it; \
             nothing was cleared"
        )
    );
    assert!(rig.kinds().is_empty(), "the request was not given up");

    let (_deadline, call) = rig.start("worker", owner());
    assert_eq!(rig.requested().await, request, "the open request is reused");
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(answer(call).await.unwrap().message_id, request);
    assert!(
        !rig.kinds().contains(&"msg.sent".to_string()),
        "no second save request"
    );
}

#[tokio::test]
async fn an_idle_seen_before_the_save_turn_is_not_its_end() {
    let mut rig = Rig::new().await;
    std::fs::write(rig.memory("worker"), "old state").unwrap();
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    // Delivered while the row still says idle (the prompt's status follows).
    rig.run(OrgCommand::DeliveryAttempted {
        message_id: request,
        attempt: 1,
        pane: "%1".into(),
    })
    .await;
    rig.run(OrgCommand::Delivered {
        message_id: request,
        session_id: "s1".into(),
        confirmation: "prompt".into(),
    })
    .await;
    // A second fact the handover must have looked at the delivery to give:
    // only then is the unchanged file below judged, and it must be waited for.
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::write(rig.memory("worker"), "new state, longer").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
}

/// A file sample that a test holds: the path, a signal that the sample was
/// taken, and the test's leave to use it.
type HeldSample = (PathBuf, oneshot::Sender<()>, oneshot::Receiver<()>);

static SAMPLES: Mutex<Vec<HeldSample>> = Mutex::new(Vec::new());

/// Called by the save right after it sampled the memory file at `path`. A
/// sample a test holds is used only when the test lets it go, so what the
/// test does meanwhile is newer than the sample. Each hold is for one sample.
pub(super) async fn sampled(path: &std::path::Path) {
    let held = {
        let mut samples = SAMPLES.lock().unwrap();
        let at = samples.iter().position(|(held, ..)| held == path);
        at.map(|at| samples.swap_remove(at))
    };
    if let Some((_, taken, go)) = held {
        taken.send(()).unwrap();
        go.await.unwrap();
    }
}

/// Hold the next sample of `path`. Returns the signal that it was taken and
/// the leave to use it.
fn hold_sample(path: &std::path::Path) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (taken, reached) = oneshot::channel();
    let (release, go) = oneshot::channel();
    SAMPLES.lock().unwrap().push((path.to_owned(), taken, go));
    (reached, release)
}

// Re-check 218: a changed or deleted file after Saved must not authorize a
// clear even if the registry has reported no work since.
#[tokio::test]
async fn handover_refuses_a_memory_file_changed_or_removed_after_saved() {
    for removed in [true, false] {
        let mut rig = Rig::new().await;
        rig.recorder.verify_memory.store(true, Ordering::Relaxed);
        let mut saved = rig.gate_request(|r| {
            matches!(r, super::Request::Execute { command, .. }
                if matches!(command.as_ref(), OrgCommand::Saved { .. }))
        });
        let (_deadline, call) = rig.start("worker", owner());
        let request = rig.requested().await;
        let memory = rig.memory("worker");
        rig.deliver(request, "s1", "%1").await;
        std::fs::write(&memory, "state written by its save turn").unwrap();
        rig.report("s1", LifecycleEvent::Idle).await;
        let (reply, committed) = commit_held(&rig.org, saved.take().await).await;
        rig.next("agent.saved").await;
        if removed {
            std::fs::remove_file(&memory).unwrap();
        } else {
            std::fs::write(&memory, "different length").unwrap();
        }
        let row = rig.registry.get_session("s1".into()).await.unwrap();
        assert_eq!(row.status, SessionStatus::Idle);
        reply.send(committed).unwrap();
        let (code, message) = refusal(answer(call).await);
        assert_eq!(code, error_code::REFUSED);
        assert!(
            message
                .ends_with("memory file changed or vanished after the save; nothing was cleared"),
            "{message}"
        );
        assert!(rig.cleared.try_recv().is_err());
    }
}

// Re-check 218: using a fresh sample after an expired, invalidated one
// lets more turns keep the save phase alive after its deadline.
#[tokio::test]
async fn an_expired_save_cannot_resample_through_more_turns() {
    let mut rig = Rig::new().await;
    let (fire, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    let memory = rig.memory("worker");
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(&memory, "new file").unwrap();
    let (sampled, release) = hold_sample(&memory);
    rig.report("s1", LifecycleEvent::Idle).await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    fire.send(()).unwrap();
    rig.turn("s1").await;
    release.send(()).unwrap();

    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::TIMEOUT);
    assert!(message.ends_with("nothing was cleared"), "{message}");
    assert!(!rig.kinds().iter().any(|kind| kind == "agent.saved"));
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn an_already_settled_save_sample_wins_at_the_deadline() {
    let mut rig = Rig::new().await;
    let (fire, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    let memory = rig.memory("worker");
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(&memory, "new file").unwrap();
    let (sampled, release) = hold_sample(&memory);
    rig.report("s1", LifecycleEvent::Idle).await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    fire.send(()).unwrap();
    release.send(()).unwrap();
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
}

/// The same order as above, with the file read made slow: the file is
/// sampled while the row still says idle, and the whole save turn runs
/// before the sample is used. The sample is from before the turn, so the
/// file is read again against the turn's end.
#[tokio::test]
async fn a_file_sampled_before_the_save_turn_is_sampled_again_at_its_end() {
    let mut rig = Rig::new().await;
    let memory = rig.memory("worker");
    std::fs::write(&memory, "old").unwrap();
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    let (sampled, release) = hold_sample(&memory);
    rig.run(OrgCommand::DeliveryAttempted {
        message_id: request,
        attempt: 1,
        pane: "%1".into(),
    })
    .await;
    rig.run(OrgCommand::Delivered {
        message_id: request,
        session_id: "s1".into(),
        confirmation: "prompt".into(),
    })
    .await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::write(&memory, "new, longer and saved").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    release.send(()).unwrap();
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
}

/// A sample that shows a changed file is not the save either when the turn
/// it was taken before removes the file: no memory file, no save, no clear.
#[tokio::test]
async fn a_file_the_save_turn_removed_after_it_was_sampled_is_not_a_save() {
    let mut rig = Rig::new().await;
    let memory = rig.memory("worker");
    std::fs::write(&memory, "initial").unwrap();
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    std::fs::write(&memory, "written before the save turn ended").unwrap();
    let (sampled, release) = hold_sample(&memory);
    rig.run(OrgCommand::DeliveryAttempted {
        message_id: request,
        attempt: 1,
        pane: "%1".into(),
    })
    .await;
    rig.run(OrgCommand::Delivered {
        message_id: request,
        session_id: "s1".into(),
        confirmation: "prompt".into(),
    })
    .await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::remove_file(&memory).unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    release.send(()).unwrap();
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(
        message,
        format!(
            "p/worker ended its save turn and there is no memory file at {}; nothing was cleared",
            memory.display()
        )
    );
    assert!(rig.cleared.try_recv().is_err());
    assert!(!rig.kinds().iter().any(|kind| kind == "agent.saved"));
}

/// The usual order (working, then the delivery): the save turn writes and
/// ends, the file is sampled, and another whole turn removes the file before
/// the sample is used. That sample is older than a turn end: the file is read
/// again, it is not there, and nothing is cleared.
#[tokio::test]
async fn a_turn_that_ends_while_the_file_is_sampled_makes_the_sample_old() {
    let mut rig = Rig::new().await;
    let memory = rig.memory("worker");
    std::fs::write(&memory, "initial").unwrap();
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    let (sampled, release) = hold_sample(&memory);
    std::fs::write(&memory, "written in the save turn").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    tokio::time::timeout(GUARD, sampled).await.unwrap().unwrap();
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    std::fs::remove_file(&memory).unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    release.send(()).unwrap();
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert!(message.contains("there is no memory file at"), "{message}");
    assert!(message.ends_with("nothing was cleared"), "{message}");
    assert!(rig.cleared.try_recv().is_err());
    assert!(!rig.kinds().iter().any(|kind| kind == "agent.saved"));
}

/// The ordering a busy daemon can produce: the agent wrote its memory file
/// before the request reached it (it asked for its own handover and wrote in
/// the same turn), and the job reads the delivery from committed state while
/// the save turn's first status is still unread in its registry channel. The
/// file has changed and the last status the job knows is idle, yet the save
/// turn has only begun. The deadline is already due, so a job that waits for
/// the turn answers "did not end", and one that takes the stale idle for the
/// turn's end answers `cleared`.
#[tokio::test]
async fn a_delivery_read_before_the_save_turns_status_does_not_end_the_save() {
    let mut rig = Rig::new().await;
    std::fs::write(rig.memory("worker"), "old state").unwrap();
    let p = HandoverParams {
        caller_server: None,
        respawn: false,
        agent: id("worker"),
        timeout_ms: 600_000,
    };
    let due = Box::pin(std::future::ready(()));
    let admitted = rig
        .service
        .admit(p, owner(), due, None, None)
        .await
        .ok()
        .unwrap();
    let job = admitted.job.await.unwrap();
    let request = rig.requested().await;
    std::fs::write(rig.memory("worker"), "written before the request arrived").unwrap();
    // The prompt: the registry shows the save turn, then the delivery is
    // committed. The job has not run yet and has read neither.
    rig.deliver(request, "s1", "%1").await;

    let (code, message) = refusal(
        answer(tokio::spawn(async move {
            let mut job = job;
            job.run().await
        }))
        .await,
    );
    assert_eq!(code, error_code::TIMEOUT);
    assert_eq!(
        message,
        "p/worker's save turn did not end in 600 s; nothing was cleared"
    );
    assert!(
        rig.cleared.try_recv().is_err(),
        "cleared before the save turn"
    );
    assert!(!rig.kinds().contains(&"agent.saved".to_string()));
}

#[tokio::test]
async fn an_agent_that_asks_for_its_own_handover_is_answered_at_once() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", from_pane("%1"));
    // Answered before anything is delivered: the caller is inside its turn.
    let result = answer(call).await.unwrap();
    assert_eq!(result.state, HandoverState::Started);
    assert_eq!(result.session_id, None);
    let request = rig.requested().await;
    assert_eq!(result.message_id, request);

    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    rig.next("agent.saved").await;
    let cleared = tokio::time::timeout(GUARD, rig.cleared.recv()).await;
    assert_eq!(cleared.unwrap(), Some(id("worker")));
    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["to"], "p/lead");
    assert_eq!(note.body["body"], format!("handover of p/worker did not complete: saved ({request}); clear confirmed; resume not confirmed: the start line could not be identified."));
}

#[tokio::test]
async fn a_failed_handover_nobody_waits_for_is_told_to_the_manager() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", from_pane("%1"));
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Started);
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;

    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["from"], "system");
    assert_eq!(note.body["to"], "p/lead", "the worker's manager");
    assert_eq!(
        note.body["body"],
        format!(
            "handover of p/worker did not complete: p/worker ended its save turn and there is \
             no memory file at {}; nothing was cleared",
            rig.memory("worker").display()
        )
    );
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn the_leads_failed_handover_is_told_to_the_owner() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("lead", from_pane("%0"));
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Started);
    let request = rig.requested().await;
    rig.deliver(request, "lead-1", "%0").await;
    rig.report("lead-1", LifecycleEvent::Idle).await;
    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["to"], "owner");
    assert!(note.body["body"]
        .as_str()
        .unwrap()
        .starts_with("handover of p/lead did not complete: "));
}

#[tokio::test]
async fn a_caller_that_waits_gets_the_refusal_and_no_note() {
    let mut rig = Rig::new().await;
    // The lead asks for the worker's handover: not the agent itself.
    let (_deadline, call) = rig.start("worker", from_pane("%0"));
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;
    let (code, _) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(rig.kinds(), ["msg.delivery_attempted", "msg.delivered"]);
}

#[tokio::test]
async fn a_failure_after_the_callers_call_has_ended_is_told_to_the_manager() {
    let mut rig = Rig::new().await;
    // The lead asks for the worker's handover and waits for the answer.
    let (_deadline, call) = rig.start("worker", from_pane("%0"));
    let request = rig.requested().await;
    // The call ends before the handover does (the daemon drops a call at
    // its deadline). Awaited, so the waiting side is gone before the end.
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    rig.deliver(request, "s1", "%1").await;
    rig.report("s1", LifecycleEvent::Idle).await;

    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["from"], "system");
    assert_eq!(note.body["to"], "p/lead", "the worker's manager");
    assert_eq!(
        note.body["body"],
        format!(
            "handover of p/worker did not complete: p/worker ended its save turn and there is \
             no memory file at {}; nothing was cleared",
            rig.memory("worker").display()
        )
    );
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn a_clear_after_its_caller_left_reports_unconfirmed_resume() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", from_pane("%0"));
    let request = rig.requested().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let cleared = tokio::time::timeout(GUARD, rig.cleared.recv()).await;
    assert_eq!(cleared.unwrap(), Some(id("worker")));
    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["to"], "p/lead");
    assert!(note.body["body"]
        .as_str()
        .unwrap()
        .contains("clear confirmed; resume not confirmed"));
    assert!(rig.kinds().is_empty());
}

#[tokio::test]
async fn a_handover_is_refused_before_anything_is_sent() {
    let mut rig = Rig::new().await;
    rig.agent("fresh", "+++\nharness='pi'\n+++\n", "%2", None)
        .await;
    rig.agent("editor", "+++\nharness='pi'\n+++\n", "%3", None)
        .await;
    rig.run(OrgCommand::EditorReady {
        agent_id: id("editor"),
    })
    .await;
    rig.kinds();
    for (name, code, reason) in [
        (
            "nobody",
            error_code::NOT_FOUND,
            "agent p/nobody was not found",
        ),
        (
            "fresh",
            error_code::REFUSED,
            "agent p/fresh is starting; only a ready agent can hand over",
        ),
        (
            "editor",
            error_code::REFUSED,
            "agent p/editor has no session; atm cannot see its turn end",
        ),
    ] {
        let (_deadline, call) = rig.start(name, owner());
        assert_eq!(
            refusal(answer(call).await),
            (code.to_string(), reason.to_string())
        );
    }
    assert!(rig.kinds().is_empty(), "nothing was sent or recorded");
}

const HELPER: &str = "a background agent is still running";

/// The agent saves and its turn ends: the handover that asked clears it.
async fn save_and_clear(rig: &mut Rig, call: Call) {
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
    assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
}

// A handover beside a running helper used to spend a save turn and then fail
// at its clear. It is refused at admission, with the reason the clear would
// have waited for, whoever asks: the owner, or the agent from its own turn.
#[tokio::test]
async fn a_handover_beside_a_running_helper_is_refused_before_anything_is_sent() {
    let mut rig = Rig::new().await;
    *rig.recorder.veto.lock().unwrap() = Some(Ok(HELPER));
    for caller in [owner(), from_pane("%1")] {
        let (_deadline, call) = rig.start("worker", caller);
        assert_eq!(
            refusal(answer(call).await),
            (
                error_code::REFUSED.to_string(),
                format!("agent p/worker was not handed over: {HELPER}; no save request was sent")
            )
        );
    }
    assert!(rig.kinds().is_empty(), "nothing was sent or recorded");
    assert!(rig.cleared.try_recv().is_err());

    // Nothing is left behind: once the helper has ended the handover runs.
    *rig.recorder.veto.lock().unwrap() = None;
    let (_deadline, call) = rig.start("worker", owner());
    save_and_clear(&mut rig, call).await;
}

// The veto only adds a refusal. A screen that could not be read is not one:
// the clear's own preflight asks again.
#[tokio::test]
async fn a_screen_that_cannot_be_read_does_not_refuse_a_handover() {
    let mut rig = Rig::new().await;
    *rig.recorder.veto.lock().unwrap() = Some(Err("the pane is busy"));
    let (_deadline, call) = rig.start("worker", owner());
    save_and_clear(&mut rig, call).await;
}

#[tokio::test]
async fn one_handover_per_agent_at_a_time() {
    let mut rig = Rig::new().await;
    let (_deadline, first) = rig.start("worker", owner());
    let request = rig.requested().await;
    let (_second_deadline, second) = rig.start("worker", owner());
    assert_eq!(
        refusal(answer(second).await),
        (
            error_code::CONFLICT.to_string(),
            "a handover of p/worker is already running".to_string()
        )
    );
    assert!(rig.kinds().is_empty(), "the second call sent nothing");
    // Another agent is not held up, and the first handover still ends.
    let (_lead_deadline, lead) = rig.start("lead", owner());
    let lead_request = rig.requested().await;
    assert_ne!(lead_request, request);
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    answer(first).await.unwrap();
    // Released: the worker can be handed over again.
    let (_third_deadline, third) = rig.start("worker", owner());
    assert_ne!(rig.requested().await, request);
    third.abort();
    lead.abort();
}

#[tokio::test]
async fn a_refused_clear_after_the_save_says_that_the_state_is_saved() {
    let mut rig = Rig::new().await;
    let reason = "agent p/worker was not cleared: the editor holds a draft; nothing was sent to %1";
    *rig.recorder.refuse.lock().unwrap() = Some(reason.into());
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(
        message,
        format!("p/worker saved its state ({request}); {reason}")
    );
    let note = rig.next("msg.sent").await;
    assert_eq!(
        note.body["body"],
        format!("handover of p/worker did not complete: saved ({request}); {reason}.")
    );
    assert_eq!(note.body["to"], "p/lead");
}

// Break caught: reporting success from clear/queue alone, accepting another
// message's receipt, or freezing the manager before the resume is confirmed.
#[tokio::test]
async fn handover_requires_exact_replayed_resume_receipt_and_current_manager() {
    use crate::org::start_line::{start_line, StartLineDisposition};
    let mut rig = Rig::new().await;
    rig.register_chief().await;
    rig.kinds();
    let (release, gate) = oneshot::channel();
    *rig.recorder.clear_gate.lock().unwrap() = Some(gate);
    rig.share("s1", 510).await;
    let (_deadline, call) = rig.start("worker", owner());
    let save = rig.requested().await;
    rig.deliver(save, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "state").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(
        tokio::time::timeout(GUARD, rig.cleared.recv())
            .await
            .unwrap(),
        Some(id("worker"))
    );
    let saved = rig.next("agent.saved").await;
    let clear = rig
        .run(OrgCommand::Clear {
            agent_id: id("worker"),
        })
        .await[0]
        .seq;
    // Use an actual Ready commit and a pending *existing* canonical start line.
    let resume = MessageId::new(
        rig.run(OrgCommand::SendMessage(start_line(&id("worker"))))
            .await[0]
            .seq,
    );
    let ready = rig
        .run(OrgCommand::SessionBound {
            agent_id: id("worker"),
            session_id: "s2".into(),
        })
        .await[0]
        .seq;
    *rig.recorder.completion.lock().unwrap() = Some(ClearOutcome {
        result: ClearResult {
            agent_id: id("worker"),
            session_id: Some("s2".into()),
        },
        ready_seq: Some(ready),
        start_line: StartLineDisposition::Track(resume),
    });
    release.send(()).unwrap();
    let done = answer(call).await.unwrap();
    assert_eq!(done.state, HandoverState::Cleared);
    assert_eq!(done.session_id, Some("s2".into()));
    // Drain the existing start-line send before looking for the outcome.
    assert_eq!(rig.next("msg.sent").await.seq, resume.seq());
    let roles = rig.root.join(".atm/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(
        roles.join("worker.md"),
        "+++\nharness='pi'\nmanager='org/chief'\n+++\nWork",
    )
    .unwrap();
    let receipt = rig
        .run(OrgCommand::Delivered {
            message_id: resume,
            session_id: "s2".into(),
            confirmation: "prompt_submit_exact_reference".into(),
        })
        .await;
    let note = rig.next("msg.sent").await;
    assert!(
        saved.seq < clear && clear < ready && ready < receipt[0].seq && receipt[0].seq < note.seq
    );
    assert_eq!(note.body["from"], "system");
    assert_eq!(note.body["to"], "org/chief");
    assert_eq!(note.body["body"], format!("handover of p/worker (context 51%) complete: saved ({save}); cleared and bound s1 -> s2; resume prompt {resume} delivered."));
    assert_eq!(rig.state().await.messages().count(), 3);
}

// Break caught: a final delivery failure is ignored and the resume watch
// waits until its deadline instead of telling the manager why it failed.
#[tokio::test]
async fn handover_resume_evidence_reports_final_failure_before_deadline() {
    use crate::org::start_line::{start_line, StartLineDisposition};

    let mut rig = Rig::new().await;
    let (release, call, save) = rig.hold_first_clear().await;
    rig.run(OrgCommand::Clear {
        agent_id: id("worker"),
    })
    .await;
    let resume = MessageId::new(
        rig.run(OrgCommand::SendMessage(start_line(&id("worker"))))
            .await[0]
            .seq,
    );
    let ready = rig
        .run(OrgCommand::SessionBound {
            agent_id: id("worker"),
            session_id: "s2".into(),
        })
        .await[0]
        .seq;
    assert_eq!(rig.next("msg.sent").await.seq, resume.seq());
    *rig.recorder.completion.lock().unwrap() = Some(ClearOutcome {
        result: ClearResult {
            agent_id: id("worker"),
            session_id: Some("s2".into()),
        },
        ready_seq: Some(ready),
        start_line: StartLineDisposition::Track(resume),
    });

    // Inhibit Tokio's auto-advance across detached journal and role reads.
    // The channel closes on panic; real time is only an outer hang guard.
    let (done, completed) = std::sync::mpsc::channel::<()>();
    let (holding, clock_held) = oneshot::channel();
    let mut clock_hold = tokio::task::spawn_blocking(move || {
        holding.send(()).unwrap();
        let _ = completed.recv_timeout(GUARD);
    });
    clock_held.await.unwrap();
    tokio::time::pause();
    let began = Instant::now();
    let note = tokio::select! {
        note = async {
            release.send(()).unwrap();
            assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
            tokio::time::advance(Duration::from_secs(15)).await;
            rig.run(OrgCommand::DeliveryFailed {
                message_id: resume,
                reason: "owner gave up".into(),
                final_failure: true,
            })
            .await;
            // A later lifecycle change is a fence: a watch that skipped
            // the failure reports the wrong reason, without waiting 30 s.
            rig.run(OrgCommand::SessionLost {
                agent_id: id("worker"),
            })
            .await;
            rig.next("msg.sent").await
        } => note,
        _ = &mut clock_hold => panic!("no terminal outcome from the resume watch before its virtual deadline"),
    };
    assert!(Instant::now() - began < Duration::from_secs(30));
    assert_eq!(note.body["to"], "p/lead");
    assert_eq!(
        note.body["body"],
        format!("handover of p/worker did not complete: saved ({save}); clear confirmed; resume not confirmed: start line {resume} failed: owner gave up.")
    );
    drop(done);
    clock_hold.await.unwrap();
}

#[test]
fn handover_resume_evidence_rejects_wrong_id_session_and_lifecycle() {
    use serde_json::json;
    let (seat, old, resume) = (id("worker"), SessionId::new("s1"), MessageId::new(8));
    let event = |kind: &str, body| Envelope {
        seq: 10,
        ts: Utc::now(),
        kind: kind.into(),
        body,
    };
    let bind = event(
        "agent.session_bound",
        json!({"agent_id":"p/worker", "session_id":"s2"}),
    );
    let receipt = |id: &str, session: &str| {
        event(
            "msg.delivered",
            json!({"message_id":id, "session_id":session, "confirmation":"prompt_submit_exact_reference"}),
        )
    };
    let delivered = receipt("m8", "s2");
    for [first, second] in [[&bind, &delivered], [&delivered, &bind]] {
        let mut facts = ResumeFacts::default();
        assert_eq!(facts.apply(first, &seat, &old, resume), Ok(None));
        assert_eq!(
            facts.apply(second, &seat, &old, resume),
            Ok(Some("s2".into()))
        );
    }
    let mut facts = ResumeFacts {
        bound: Some("s2".into()),
        receipt: None,
    };
    assert_eq!(
        facts.apply(&receipt("m7", "s2"), &seat, &old, resume),
        Ok(None)
    );
    for session in ["s1", "s3", "pending-42"] {
        assert_eq!(
            facts.apply(&receipt("m8", session), &seat, &old, resume),
            Err("start line m8 was not confirmed in the replacement session".into())
        );
    }
    let down = event("agent.down", json!({"agent_id":"p/worker"}));
    assert_eq!(
        facts.apply(&down, &seat, &old, resume),
        Err("the agent left the cleared lifecycle".into())
    );
    // A different watch with no rejected receipt latched from above.
    let mut facts = ResumeFacts {
        bound: Some("s2".into()),
        receipt: None,
    };
    let failure = |message_id, final_failure| {
        let fact = OrgEvent::MessageDeliveryFailed {
            message_id,
            reason: "owner gave up".into(),
            final_failure,
        };
        event(fact.kind(), fact.to_body())
    };
    assert_eq!(
        facts.apply(&failure(MessageId::new(7), true), &seat, &old, resume),
        Ok(None)
    );
    assert_eq!(
        facts.apply(&failure(resume, false), &seat, &old, resume),
        Ok(None)
    );
    assert_eq!(
        facts.apply(&failure(resume, true), &seat, &old, resume),
        Err("start line m8 failed: owner gave up".into())
    );
}

// Break caught: a registry update is ignored; the 250 ms backoff must not be
// able to satisfy this test, even if the scheduler auto-advances paused time.
#[tokio::test]
async fn handover_clear_retries_after_a_same_session_update() {
    let mut rig = Rig::new().await;
    let (parked, wait_entered) = oneshot::channel();
    *rig.recorder.parked.lock().unwrap() = Some(parked);
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, request) = rig.hold_first_clear().await;
    assert_eq!(
        rig.kinds(),
        ["msg.delivery_attempted", "msg.delivered", "agent.saved"]
    );
    *rig.recorder.blocked.lock().unwrap() = None;
    tokio::time::pause(); // no more filesystem work until after the retry
    let before = Instant::now();
    release.send(()).unwrap();
    tokio::time::timeout(GUARD, wait_entered)
        .await
        .unwrap()
        .unwrap();
    rig.share("s1", 510).await;
    assert_eq!(
        tokio::time::timeout(GUARD, rig.cleared.recv())
            .await
            .unwrap(),
        Some(id("worker"))
    );
    assert_eq!(
        Instant::now() - before,
        Duration::ZERO,
        "the timer, not the registry event, woke the retry"
    );
    tokio::time::resume();
    let result = answer(call).await.unwrap();
    assert_eq!(result.message_id, request);
    assert_eq!(result.session_id, Some(SessionId::new("after-clear")));
    assert!(rig.cleared.try_recv().is_err());
    let note = rig.next("msg.sent").await;
    assert_eq!(note.body["to"], "p/lead", "not a new save request");
    assert!(rig.kinds().is_empty(), "did not queue another save");
}

// Break caught: a harmless Updated coalesces away the following Removed, so
// the restored tuple hides that this seat disappeared while the job waited.
#[tokio::test]
async fn handover_clear_keeps_queued_removal_before_resume() {
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, _) = rig.hold_first_clear().await;
    tokio::time::pause();
    rig.share("s1", 510).await;
    rig.registry.remove("s1".into()).await.unwrap();
    let mut row = SessionDomain::new("s1".into(), AgentType::GeneralPurpose, Model::Unknown);
    row.harness = Harness::Pi;
    row.tmux_pane = Some("%1".into());
    rig.registry.register(row).await.unwrap();
    rig.share("s1", 520).await;
    *rig.recorder.blocked.lock().unwrap() = None;
    release.send(()).unwrap();
    let result = answer(call).await;
    assert_eq!(refusal(result).0, error_code::REFUSED);
    assert!(
        rig.cleared.try_recv().is_err(),
        "removal allowed another preflight"
    );
}

// Break caught: skipping over a pane move after the first same-session wake.
#[tokio::test]
async fn handover_clear_keeps_queued_pane_move_before_return() {
    use crate::registry::{RegistryActor, SessionEvent};
    let (requests, receive) = mpsc::channel(64);
    let (events, _) = broadcast::channel(64);
    let actor = tokio::spawn(RegistryActor::new(receive, events.clone()).run());
    let mut rig = Rig::with_registry(RegistryHandle::new(requests, events.clone())).await;
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, _) = rig.hold_first_clear().await;
    tokio::time::pause();
    rig.share("s1", 510).await;
    // The snapshot matches again; only the notifications witness the move.
    let mut row = rig.registry.get_session("s1".into()).await.unwrap();
    for pane in ["%2", "%1"] {
        row.tmux_pane = Some(pane.into());
        events
            .send(SessionEvent::Updated {
                sequence: 1,
                session: Box::new(row.clone()),
            })
            .unwrap();
    }
    *rig.recorder.blocked.lock().unwrap() = None;
    release.send(()).unwrap();
    let result = answer(call).await;
    assert_eq!(refusal(result).0, error_code::REFUSED);
    assert!(
        rig.cleared.try_recv().is_err(),
        "pane move allowed another preflight"
    );
    actor.abort();
    let _ = actor.await;
}

const UNPROVEN: &str =
    "superseded: could not confirm the seat stayed idle after its save; nothing was cleared";

// Break caught (review 203, finding 2): unrelated traffic overflows the job's
// registry ring while its clear waits. What was lost may have been a whole
// turn of the seat, and an idle row afterwards does not show that it was not.
// So the handover stops whatever the seat did meanwhile: nothing, a turn that
// still runs, or a turn that already ended.
#[tokio::test]
async fn handover_clear_stops_when_registry_events_were_lost() {
    for turn in [None, Some(false), Some(true)] {
        let mut rig = Rig::new().await;
        *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
        let (release, call, save) = rig.hold_first_clear().await;
        if let Some(finished) = turn {
            rig.report("s1", LifecycleEvent::WorkingStart).await;
            if finished {
                rig.report("s1", LifecycleEvent::Idle).await;
            }
        }
        tokio::time::pause();
        rig.lag_registry().await;
        // The obstacle is gone and the row is idle (or not): no proof either way.
        *rig.recorder.blocked.lock().unwrap() = None;
        release.send(()).unwrap();
        let (code, message) = refusal(answer(call).await);
        tokio::time::resume();
        assert_eq!(code, error_code::REFUSED, "turn: {turn:?}");
        assert_eq!(
            message,
            format!("p/worker saved its state ({save}); {UNPROVEN}"),
            "turn: {turn:?}"
        );
        assert_eq!(
            rig.recorder.asked.lock().unwrap().len(),
            1,
            "turn: {turn:?}: cleared without proof that the save is current"
        );
    }
}

// Break caught (review 203, finding 1): the session works between the save's
// commit and the first clear attempt, and is idle again when the attempt
// looks. The response to the committed save is held meanwhile, so the job has
// not looked at anything since. A share that moves on the idle row is no work.
#[tokio::test]
async fn a_turn_between_the_save_and_the_first_clear_is_not_cleared() {
    for worked in [false, true] {
        let mut rig = Rig::new().await;
        let mut gate = rig.gate_request(|r| {
            matches!(r, super::Request::Execute { command, .. }
                if matches!(command.as_ref(), OrgCommand::Saved { .. }))
        });
        let (_deadline, call) = rig.start("worker", owner());
        let save = rig.requested().await;
        rig.deliver(save, "s1", "%1").await;
        std::fs::write(rig.memory("worker"), "state").unwrap();
        rig.report("s1", LifecycleEvent::Idle).await;
        let (reply, result) = commit_held(&rig.org, gate.take().await).await;
        rig.next("agent.saved").await;
        rig.share("s1", 630).await;
        if worked {
            rig.turn("s1").await;
        }
        reply.send(result).unwrap();
        let answered = answer(call).await;
        if worked {
            assert_eq!(
                refusal(answered).1,
                format!("p/worker saved its state ({save}); {SUPERSEDED}")
            );
            assert!(rig.cleared.try_recv().is_err(), "a newer turn was cleared");
        } else {
            assert_eq!(answered.unwrap().state, HandoverState::Cleared);
            assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
        }
    }
}

#[tokio::test]
async fn handover_clear_recovers_lagged_committed_evidence() {
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, save) = rig.hold_first_clear().await;
    let saved = rig.next("agent.saved").await;
    // Overflow just this notification ring; the authoritative cursor has not moved.
    rig.lag_committed(&saved);
    tokio::time::pause();
    rig.finish_lagged_retry(release, call, save).await;
}

#[tokio::test]
async fn handover_clear_rejects_missing_registry_row_hidden_by_lag() {
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, _) = rig.hold_first_clear().await;
    tokio::time::pause();
    rig.registry.remove("s1".into()).await.unwrap();
    rig.lag_registry().await;
    *rig.recorder.blocked.lock().unwrap() = None;
    release.send(()).unwrap();
    let (code, reason) = refusal(answer(call).await);
    tokio::time::resume();
    assert_eq!(code, error_code::REFUSED);
    // The removal itself was among the lost events: all the job can say is
    // that it cannot show the seat stayed as it saved.
    assert!(reason.ends_with(UNPROVEN), "{reason}");
    assert!(rig.cleared.try_recv().is_err());
}

#[tokio::test]
async fn handover_clear_rejects_committed_lifecycle_hidden_by_lag() {
    let mut rig = Rig::new().await;
    let journal = Arc::new(Mutex::new(Vec::<Envelope>::new()));
    rig.service.org.reads = Some(super::watch::ReadAccess {
        notice_attempts: Default::default(),
        reader: super::storage::Reader::in_memory_for_test({
            let journal = journal.clone();
            move |after, fence, topics| {
                assert!(
                    topics.is_empty(),
                    "finite cursor requires an unfiltered watch"
                );
                Ok(super::storage::Page {
                    records: journal
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|event| after < event.seq && event.seq <= fence)
                        .cloned()
                        .collect(),
                    scanned: fence,
                })
            }
        }),
    });
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (release, call, _) = rig.hold_first_clear().await;
    let saved = rig.next("agent.saved").await;
    let before = rig.state().await;
    let lost = rig
        .run(OrgCommand::SessionLost {
            agent_id: id("worker"),
        })
        .await;
    let bound = rig
        .run(OrgCommand::SessionBound {
            agent_id: id("worker"),
            session_id: "s1".into(),
        })
        .await;
    journal
        .lock()
        .unwrap()
        .extend(lost.into_iter().chain(bound));
    let after = rig.state().await;
    for state in [&before, &after] {
        let agent = state.agent(&id("worker")).unwrap();
        assert_eq!(agent.status, atm_org::AgentStatus::Ready);
        assert_eq!(agent.pane.as_deref(), Some("%1"));
        assert_eq!(agent.session_id, Some("s1".into()));
    }
    // All retained notifications are harmless; only replay can see the change.
    rig.lag_committed(&saved);
    tokio::time::pause();
    *rig.recorder.blocked.lock().unwrap() = None;
    release.send(()).unwrap();
    let (code, reason) = refusal(answer(call).await);
    tokio::time::resume();
    assert_eq!(code, error_code::REFUSED);
    assert!(
        reason
            .ends_with("agent p/worker no longer has its saved session s1 on %1; nothing was sent"),
        "{reason}"
    );
    assert!(rig.cleared.try_recv().is_err());
}

// Break caught: a genuine parked read failure loses the last safe-editor
// refusal in the RPC or the manager's terminal note.
#[tokio::test]
async fn handover_clear_reports_last_refusal_when_reread_fails() {
    let mut rig = Rig::new().await;
    let mut reread = rig.gate_request(|r| matches!(r, super::Request::SnapshotAt(_)));
    *rig.recorder.blocked.lock().unwrap() = Some("the session is not idle");
    let (release, call, save) = rig.hold_first_clear().await;
    let saved = rig.next("agent.saved").await;
    rig.lag_committed(&saved);
    tokio::time::pause();
    release.send(()).unwrap();
    drop(reread.take().await); // the snapshot reply channel closes without an answer
    let (code, reply) = refusal(answer(call).await);
    tokio::time::resume();
    assert_eq!(code, error_code::UNAVAILABLE);
    let reason = reply
        .strip_prefix(&format!("p/worker saved its state ({save}); "))
        .unwrap();
    assert!(
        reason.starts_with("could not wait for another screen observation ("),
        "{reason}"
    );
    assert!(reason.ends_with("; last clear refusal: agent p/worker was not cleared: the session is not idle; nothing was sent to %1"), "{reason}");
    let note = rig.next("msg.sent").await;
    assert_eq!(
        note.body["body"],
        format!("handover of p/worker did not complete: saved ({save}); {reason}.")
    );
    assert_eq!(note.body["to"], "p/lead");
    assert!(rig.cleared.try_recv().is_err());
}

// Break caught: expiry loses to a ready failed re-read, or cancellation
// leaves a parked re-read live. Neither may reach another preflight.
#[tokio::test]
async fn handover_clear_bounds_lagged_reread_by_cutoff_and_shutdown() {
    for cancel in [false, true] {
        let mut rig = Rig::new().await;
        let mut reread = rig.gate_request(|r| matches!(r, super::Request::SnapshotAt(_)));
        *rig.recorder.blocked.lock().unwrap() = Some("the session is not idle");
        let (release, call, _) = rig.hold_first_clear().await;
        let saved = rig.next("agent.saved").await;
        rig.lag_committed(&saved);
        tokio::time::pause();
        release.send(()).unwrap();
        let held = reread.take().await;
        *rig.recorder.blocked.lock().unwrap() = None;
        if cancel {
            rig.service_stop.cancel();
        } else {
            // The snapshot's own timeout also becomes ready on this clock jump.
            tokio::time::advance(CLEAR_WAIT).await;
        }
        let (code, reason) = refusal(answer(call).await);
        drop(held);
        tokio::time::resume();
        if cancel {
            assert_eq!(code, error_code::UNAVAILABLE);
        } else {
            assert_eq!(code, error_code::REFUSED);
            assert!(reason.contains("clear retry window expired"), "{reason}");
        }
        assert!(rig.cleared.try_recv().is_err());
    }
}

// Break caught: the watcher keeps its organisation sender until a pending
// look reaches the read deadline, even after agent-service shutdown.
#[tokio::test]
async fn handover_watch_stops_while_snapshot_pending() {
    let mut rig = Rig::new().await;
    let mut fence = rig.gate_request(|request| matches!(request, super::Request::Snapshot(_)));
    spawn_handover_watch(rig.service.clone(), rig.service_stop.clone());
    tokio::time::pause();
    rig.turn("s1").await;
    let super::Request::Snapshot(reply) = fence.take().await else {
        panic!("held request was not a watcher snapshot");
    };
    assert!(!reply.is_closed(), "the snapshot must still be pending");

    // Leave the reply held so only cancellation can finish the look
    // before the snapshot's virtual deadline.
    let stopped_at = Instant::now();
    rig.service_stop.cancel();
    fence.finish(&mut rig).await;
    assert_eq!(
        stopped_at,
        Instant::now(),
        "watcher waited for the snapshot deadline after shutdown"
    );
    assert!(reply.is_closed(), "watcher kept waiting for the snapshot");
}

// Break caught: resolver shutdown leaves the detached job waiting on
// broadcast senders it owns; the timer wakes it for another preflight.
#[tokio::test]
async fn handover_clear_stops_parked_retry_on_agent_service_shutdown() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut rig = Rig::new().await;
    let hold_look = Arc::new(AtomicBool::new(false));
    let mut fence = rig.gate_request({
        let hold_look = hold_look.clone();
        move |request| {
            hold_look.load(Ordering::Relaxed) && matches!(request, super::Request::Snapshot(_))
        }
    });
    *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
    let (parked, wait_entered) = oneshot::channel();
    *rig.recorder.parked.lock().unwrap() = Some(parked);
    let (release, call, _) = rig.hold_first_clear().await;
    tokio::time::pause();
    // Keep the watcher in the shutdown proof, but park its next look before
    // the detached role read can race the paused clock. The other seat's
    // turn gives the watcher work without waking the worker's retry.
    hold_look.store(true, Ordering::Relaxed);
    spawn_handover_watch(rig.service.clone(), rig.service_stop.clone());
    rig.turn("lead-1").await;
    let super::Request::Snapshot(watcher_reply) = fence.take().await else {
        panic!("held request was not a watcher snapshot");
    };
    assert!(
        !watcher_reply.is_closed(),
        "the watcher must be in its look"
    );
    release.send(()).unwrap();
    tokio::time::timeout(GUARD, wait_entered)
        .await
        .unwrap()
        .unwrap();
    *rig.recorder.blocked.lock().unwrap() = None;
    let stopped_at = Instant::now();
    rig.service_stop.cancel();
    let result = answer(call).await;
    assert_eq!(refusal(result).0, error_code::UNAVAILABLE);
    fence.finish(&mut rig).await;
    assert_eq!(
        stopped_at,
        Instant::now(),
        "the parked job waited past shutdown"
    );
    assert!(
        watcher_reply.is_closed(),
        "watcher kept waiting for its snapshot"
    );
    assert!(
        rig.cleared.try_recv().is_err(),
        "service shutdown allowed another preflight"
    );
    assert_eq!(
        rig.recorder.waits.lock().unwrap().last(),
        Some(&None),
        "parked overlay leaked"
    );
}

// Break caught: after physical clear has been acknowledged to the command,
// its retained job still owns the receipt watch past agent-service shutdown.
#[tokio::test]
async fn handover_clear_stops_confirmation_on_agent_service_shutdown() {
    use super::start_line::{start_line, StartLineDisposition};
    let mut rig = Rig::new().await;
    let fence = rig.gate(None);
    spawn_handover_watch(rig.service.clone(), rig.service_stop.clone());
    let (release, call, _) = rig.hold_first_clear().await;
    rig.run(OrgCommand::Clear {
        agent_id: id("worker"),
    })
    .await;
    rig.bind("worker", "s2", "%1").await;
    let resume = MessageId::new(
        rig.run(OrgCommand::SendMessage(start_line(&id("worker"))))
            .await[0]
            .seq,
    );
    *rig.recorder.completion.lock().unwrap() = Some(ClearOutcome {
        result: ClearResult {
            agent_id: id("worker"),
            session_id: Some("s2".into()),
        },
        ready_seq: Some(resume.seq()),
        start_line: StartLineDisposition::Track(resume),
    });
    tokio::time::pause();
    let watchers = rig.org.committed.receiver_count();
    release.send(()).unwrap();
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
    assert_eq!(
        rig.org.committed.receiver_count(),
        watchers + 1,
        "waiting on live receipt evidence"
    );
    let stopped_at = Instant::now();
    rig.service_stop.cancel();
    // Fence on the retained job dropping its request sender. The org and
    // registry actors deliberately remain available during this shutdown.
    fence.finish(&mut rig).await;
    assert_eq!(
        stopped_at,
        Instant::now(),
        "confirmation survived shutdown until its deadline"
    );
    assert!(!rig
        .state()
        .await
        .messages()
        .any(|m| m.content.body.starts_with("handover of ")));
}

// Break caught: a draft removed without any new turn is never checked again;
// or an event flood extends the first refusal's fixed deadline.
#[tokio::test]
async fn handover_clear_backoff_and_cutoff_need_no_new_turn() {
    for expires in [false, true] {
        let mut rig = Rig::new().await;
        let (release, gate) = oneshot::channel();
        *rig.recorder.clear_gate.lock().unwrap() = Some(gate);
        *rig.recorder.blocked.lock().unwrap() = Some("the editor is not empty and idle");
        let (_deadline, call) = rig.start("worker", owner());
        let request = rig.requested().await;
        rig.deliver(request, "s1", "%1").await;
        std::fs::write(rig.memory("worker"), "state").unwrap();
        rig.report("s1", LifecycleEvent::Idle).await;
        assert_eq!(
            tokio::time::timeout(GUARD, rig.cleared.recv())
                .await
                .unwrap(),
            Some(id("worker"))
        );
        tokio::time::pause(); // all filesystem work is already done
        let start = Instant::now();
        release.send(()).unwrap();
        // Return of the first refused preflight and the second attempt are
        // in-memory fences; Tokio can advance only its virtual clock here.
        assert_eq!(
            tokio::time::timeout(GUARD, rig.cleared.recv())
                .await
                .unwrap(),
            Some(id("worker"))
        );
        // Tokio's virtual timer rounds a deadline up to its next 1 ms tick.
        assert!((250..=251).contains(&(Instant::now() - start).as_millis()));
        if expires {
            // The last refusal is distinct from the first; keep the window
            // anchored even though new registry frames are continually ready.
            *rig.recorder.blocked.lock().unwrap() = Some("the session is not idle");
            for share in 510..525 {
                rig.share("s1", share).await;
            }
            tokio::time::advance(CLEAR_WAIT).await;
            let (_code, message) = refusal(call.await.unwrap());
            assert!(
                message.contains("clear retry window expired; last clear refusal:"),
                "{message}"
            );
            assert!(message.contains("the session is not idle"), "{message}");
        } else {
            // The real capture test covers how the screen refusal is made;
            // this scripted clear service only substitutes the next frame.
            *rig.recorder.blocked.lock().unwrap() = None;
            let result = call.await.unwrap().unwrap();
            assert_eq!(result.message_id, request);
            assert_eq!(result.session_id, Some(SessionId::new("after-clear")));
            assert!((750..=752).contains(&(Instant::now() - start).as_millis()));
            assert_eq!(rig.cleared.try_recv().unwrap(), id("worker"));
            assert!(rig.cleared.try_recv().is_err());
        }
        tokio::time::resume();
        let waits = rig.recorder.waits.lock().unwrap();
        assert_eq!(waits.first().unwrap().as_deref(), Some(format!("handover saved ({request}); waiting for a safe editor to clear: the editor is not empty and idle").as_str()));
        assert_eq!(waits.last(), Some(&None));
    }
}

const FOCUSED: &str = "the pane is focused";
const SUPERSEDED: &str = "superseded: the session worked after it saved; nothing was cleared";

// Break caught: the 20 s window that gave up on a pane its owner was looking
// at. Nothing is typed while the clear waits, so a temporary obstacle is
// waited for, and every attempt gets the whole clear timeout of its own.
#[tokio::test]
async fn handover_clear_waits_minutes_for_a_focused_pane_and_then_clears() {
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
    let (release, call, save) = rig.hold_first_clear().await;
    tokio::time::pause(); // all filesystem work is already done
    let start = Instant::now();
    release.send(()).unwrap();
    // Nine minutes of refused preflights, in memory only.
    for _ in 0..9 {
        tokio::time::advance(Duration::from_secs(60)).await;
    }
    *rig.recorder.blocked.lock().unwrap() = None;
    let result = answer(call).await.unwrap();
    let waited = Instant::now() - start;
    tokio::time::resume();
    assert_eq!(result.state, HandoverState::Cleared);
    assert_eq!(result.message_id, save);
    assert!(waited >= Duration::from_secs(540), "{waited:?}");
    let asked = rig.recorder.asked.lock().unwrap().clone();
    assert!(asked.len() > 2, "the wait did not look again: {asked:?}");
    // The attempt that cleared, minutes in, had the whole clear timeout: on
    // the paused clock, to the tick.
    let (at, finish_by) = *asked.last().unwrap();
    assert_eq!(finish_by - at, CLEAR_TIMEOUT);
    assert_eq!(
        rig.recorder
            .waits
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .as_deref(),
        Some(
            format!("handover saved ({save}); waiting for a safe editor to clear: {FOCUSED}")
                .as_str()
        )
    );
    // The usual note of a handover the recorder cleared: no expiry in it.
    let note = rig.next("msg.sent").await;
    assert_eq!(
        note.body["body"],
        format!(
            "handover of p/worker did not complete: saved ({save}); clear confirmed; \
             resume not confirmed: the start line could not be identified."
        )
    );
}

/// Sends every info line's fields on, as `name=value` pairs.
struct InfoLines(mpsc::UnboundedSender<String>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for InfoLines {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={value:?};", field.name()));
            }
        }
        if *event.metadata().level() == tracing::Level::INFO {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            let _ = self.0.send(fields.0);
        }
    }
}

// Break caught: the wait leaves no trace of what held the clear (the debug
// line the live daemon never wrote), or one line for every look.
#[tokio::test]
async fn handover_clear_wait_logs_each_change_of_its_refusal() {
    use tracing_subscriber::layer::SubscriberExt;
    const DRAFT: &str = "the editor is not empty and idle";
    // tracing caches each callsite's interest. While only one dispatcher is
    // registered it asks just the thread that hits the callsite first, so a
    // parallel test could switch the line off for this one. An idle second
    // dispatcher makes it ask every live one (as the registry's tests do).
    static IDLE: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    IDLE.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    let (lines, mut logged) = mpsc::unbounded_channel();
    // The runtime has one thread, so the handover's task logs here too.
    let _logs =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(InfoLines(lines)));
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
    let (release, call, save) = rig.hold_first_clear().await;
    tokio::time::pause(); // all filesystem work is already done
    release.send(()).unwrap();
    // Every step is one more refused look, for this reason.
    for reason in [FOCUSED, FOCUSED, DRAFT, DRAFT, FOCUSED] {
        *rig.recorder.blocked.lock().unwrap() = Some(reason);
        let looks = rig.recorder.asked.lock().unwrap().len();
        while rig.recorder.asked.lock().unwrap().len() == looks {
            tokio::time::advance(FIRST_BACKOFF).await;
        }
    }
    *rig.recorder.blocked.lock().unwrap() = None;
    answer(call).await.unwrap();
    tokio::time::resume();
    let waits: Vec<String> = std::iter::from_fn(|| logged.try_recv().ok())
        .filter(|line| line.contains("message=Handover clear waiting;"))
        .collect();
    assert_eq!(waits.len(), 3, "{waits:?}");
    for (line, reason) in waits.iter().zip([FOCUSED, DRAFT, FOCUSED]) {
        for field in [
            format!("refusal=\"{reason}\";"),
            "agent=p/worker;".to_owned(),
            "pane=%1;".to_owned(),
            format!("save={save};"),
        ] {
            assert!(line.contains(&field), "{field} is not in {line}");
        }
    }
}

// The deadline case. A handover by hand may wait at the clear for ten minutes
// more than it did. Its caller must still get the answer in the longest legal
// case: the longest save, a clear that is let through as the wait ends, and
// that clear taking all the time it is given.
#[tokio::test]
async fn the_longest_handover_answers_inside_the_methods_deadline() {
    let mut rig = Rig::new().await;
    *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
    let (release, call, _) = rig.hold_first_clear().await;
    tokio::time::pause(); // all filesystem work is already done
    let saved = Instant::now();
    release.send(()).unwrap();
    // Refused until just before the wait is over.
    while Instant::now() + MAX_BACKOFF < saved + CLEAR_WAIT {
        tokio::time::advance(MAX_BACKOFF).await;
    }
    // The attempt that is let through is held for all the time it was given.
    let before = rig.recorder.asked.lock().unwrap().len();
    let (finish, gate) = oneshot::channel();
    *rig.recorder.clear_gate.lock().unwrap() = Some(gate);
    *rig.recorder.blocked.lock().unwrap() = None;
    while rig.recorder.clear_gate.lock().unwrap().is_some() {
        tokio::time::advance(Duration::from_millis(250)).await;
    }
    let asked = rig.recorder.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), before + 1, "one more attempt, and it is held");
    let (last, finish_by) = *asked.last().unwrap();
    assert!(
        last > saved + CLEAR_WAIT - 2 * MAX_BACKOFF,
        "not at the end of the wait"
    );
    tokio::time::advance(finish_by - Instant::now()).await;
    finish.send(()).unwrap();
    assert_eq!(answer(call).await.unwrap().state, HandoverState::Cleared);
    let after_save = Instant::now() - saved;
    tokio::time::resume();
    // No attempt is given time beyond the wait and one clear.
    for (_, finish_by) in asked {
        assert!(finish_by <= saved + CLEAR_WAIT + CLEAR_TIMEOUT);
    }
    assert!(after_save <= AFTER_SAVE, "{after_save:?}");
    let longest_save = Duration::from_millis(*HANDOVER_TIMEOUT_MS.end());
    assert!(
        longest_save + after_save <= METHOD_DEADLINE,
        "the method gives up before its longest handover answers"
    );
    // Room for the answer itself, as before.
    assert!(AFTER_SAVE - (CLEAR_WAIT + CLEAR_TIMEOUT) >= Duration::from_secs(30));
}

// Break caught: a clear that waited goes ahead on a save that is no longer
// the session's last word. The owner typed or mail was delivered while it
// waited: the session worked, so the memory file is stale. The turn may even
// have ended again before the job looks (`queued`).
#[tokio::test]
async fn handover_clear_is_superseded_when_the_session_works_after_its_save() {
    for queued in [false, true] {
        let mut rig = Rig::new().await;
        let (parked, wait_entered) = oneshot::channel();
        *rig.recorder.parked.lock().unwrap() = Some(parked);
        *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
        let (release, call, save) = rig.hold_first_clear().await;
        if queued {
            // Behind an idle update, so the turn is found in the backlog.
            rig.share("s1", 510).await;
            rig.turn("s1").await;
        }
        tokio::time::pause();
        release.send(()).unwrap();
        tokio::time::timeout(GUARD, wait_entered)
            .await
            .unwrap()
            .unwrap();
        // The obstacle is gone: only the staleness can stop the clear now.
        *rig.recorder.blocked.lock().unwrap() = None;
        let before = rig.recorder.asked.lock().unwrap().len();
        if !queued {
            rig.report("s1", LifecycleEvent::WorkingStart).await;
        }
        let (code, message) = refusal(answer(call).await);
        tokio::time::resume();
        assert_eq!(code, error_code::REFUSED, "queued: {queued}");
        assert_eq!(
            message,
            format!("p/worker saved its state ({save}); {SUPERSEDED}")
        );
        assert_eq!(
            rig.recorder.asked.lock().unwrap().len(),
            before,
            "queued: {queued}: a stale save was cleared"
        );
        let note = rig.next("msg.sent").await;
        assert_eq!(
            note.body["body"],
            format!("handover of p/worker did not complete: saved ({save}); {SUPERSEDED}.")
        );
        assert_eq!(rig.recorder.waits.lock().unwrap().last(), Some(&None));
    }
}

// Break caught: the longer wait goes on for a seat that is no longer the one
// that saved. A change of identity stops it at that moment, minutes in.
#[tokio::test]
async fn handover_clear_wait_stops_at_once_when_the_seat_changes() {
    use crate::registry::{RegistryActor, SessionEvent};
    let (requests, receive) = mpsc::channel(64);
    let (events, _) = broadcast::channel(64);
    let actor = tokio::spawn(RegistryActor::new(receive, events.clone()).run());
    let mut rig = Rig::with_registry(RegistryHandle::new(requests, events.clone())).await;
    *rig.recorder.blocked.lock().unwrap() = Some(FOCUSED);
    let (release, call, _) = rig.hold_first_clear().await;
    let mut row = rig.registry.get_session("s1".into()).await.unwrap();
    tokio::time::pause();
    release.send(()).unwrap();
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(60)).await;
    }
    let before = rig.recorder.asked.lock().unwrap().len();
    assert!(before > 2, "the wait did not look again");
    // The session shows up on another pane; nothing else has changed.
    row.tmux_pane = Some("%2".into());
    let moved_at = Instant::now();
    events
        .send(SessionEvent::Updated {
            sequence: 1,
            session: Box::new(row),
        })
        .unwrap();
    let (code, reason) = refusal(answer(call).await);
    assert_eq!(Instant::now(), moved_at, "the wait went on after the move");
    tokio::time::resume();
    assert_eq!(code, error_code::REFUSED);
    assert!(
        reason
            .ends_with("agent p/worker no longer has its saved session s1 on %1; nothing was sent"),
        "{reason}"
    );
    assert_eq!(rig.recorder.asked.lock().unwrap().len(), before);
    actor.abort();
    let _ = actor.await;
}

#[tokio::test]
async fn a_job_that_loses_its_ready_session_fails_only_its_undelivered_save() {
    for rebind in [true, false] {
        let mut rig = Rig::new().await;
        let (_deadline, call) = rig.start("worker", owner());
        let save = rig.requested().await;
        // Another note to the same seat is not owned by this job.
        let mut mail = save_request(&id("worker"), &rig.memory("worker"));
        mail.body = "other mail".into();
        let other = MessageId::new(rig.run(OrgCommand::SendMessage(mail)).await[0].seq);
        if rebind {
            rig.bind("worker", "s2", "%1").await;
        } else {
            rig.run(OrgCommand::Down {
                agent_id: id("worker"),
                reason: "pane gone".into(),
            })
            .await;
        }
        let (code, message) = refusal(answer(call).await);
        assert_eq!(code, error_code::REFUSED);
        assert_eq!(message, format!("the save request {save} could not be delivered to p/worker: superseded: the handover save belongs to a previous session; nothing was cleared"));
        let state = rig.state().await;
        assert_eq!(state.message(&save).unwrap().status, DeliveryStatus::Failed);
        assert_eq!(
            state.message(&other).unwrap().status,
            DeliveryStatus::Queued
        );
        let failure = rig.next("msg.delivery_failed").await;
        assert_eq!(failure.body["message_id"], save.to_string());
        assert_eq!(failure.body["final"], true);
        assert!(!rig.kinds().contains(&"msg.delivery_failed".to_string()));
    }
}

#[tokio::test]
async fn a_session_end_before_reconciliation_retires_its_delivering_save() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", owner());
    let save = rig.requested().await;
    rig.run(OrgCommand::DeliveryAttempted {
        message_id: save,
        attempt: 1,
        pane: "%1".into(),
    })
    .await;
    rig.registry.remove("s1".into()).await.unwrap();
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert!(message.contains("session ended"), "{message}");
    assert_eq!(
        rig.state().await.message(&save).unwrap().status,
        DeliveryStatus::Failed
    );
}

#[tokio::test]
async fn an_agent_that_leaves_its_session_is_not_cleared() {
    let mut rig = Rig::new().await;
    let (_deadline, call) = rig.start("worker", owner());
    let request = rig.requested().await;
    rig.deliver(request, "s1", "%1").await;
    // Somebody cleared it by hand meanwhile: it is bound to another session.
    rig.bind("worker", "s2", "%1").await;
    let (code, message) = refusal(answer(call).await);
    assert_eq!(code, error_code::REFUSED);
    assert_eq!(
        message,
        "p/worker is no longer ready in the session it was asked to save in; nothing was cleared"
    );
    assert_eq!(
        rig.state().await.message(&request).unwrap().status,
        DeliveryStatus::Delivered
    );
    assert!(!rig.kinds().iter().any(|k| k == "msg.delivery_failed"));
    assert!(rig.cleared.try_recv().is_err());
}

// The note at the context line.

#[tokio::test]
async fn context_note_names_the_agent_its_share_and_its_manager() {
    let rig = Rig::new().await;
    let state = rig.state().await;
    let now = Utc::now();
    let limits = HandoverLimits::default();
    let s1 = SessionId::new("s1");
    assert_eq!(context_note(&state, &s1, 59.99, &limits, now), None);
    let (agent, note) = context_note(&state, &s1, 60.0, &limits, now).unwrap();
    assert_eq!(agent, id("worker"));
    assert_eq!(
        note,
        MessageContent {
            delivery_notice: None,
            from: Address::System,
            to: Address::Agent(id("lead")),
            kind: MessageKind::Note,
            body: "agent p/worker is at 60% of its context (line 60%). \
                   Hand it over: atm agent handover p/worker"
                .into(),
            attachments: Vec::new(),
            task: None,
            post: None,
        }
    );
    // The line is the policy's, passed in: nothing here knows 60.
    let seventy = HandoverLimits {
        context_line_percent: 70,
        ..limits
    };
    assert_eq!(context_note(&state, &s1, 69.99, &seventy, now), None);
    let (_, note) = context_note(&state, &s1, 70.4, &seventy, now).unwrap();
    assert!(note.body.contains("is at 70% of its context (line 70%)"));
    // The lead has no manager: its note goes to the owner.
    let lead = SessionId::new("lead-1");
    let (agent, note) = context_note(&state, &lead, 65.0, &limits, now).unwrap();
    assert_eq!((agent, note.to), (id("lead"), Address::Owner));
    // A session no ready agent is bound to gets no note.
    let unbound = SessionId::new("other");
    assert_eq!(context_note(&state, &unbound, 90.0, &limits, now), None);
    // An agent that is not ready gets none, though it keeps its session.
    rig.run(OrgCommand::Stuck {
        agent_id: id("worker"),
        reason: "a dialog nobody answered".into(),
    })
    .await;
    let stuck = rig.state().await;
    let worker = stuck.agent(&id("worker")).unwrap();
    assert_eq!(worker.session_id.as_ref(), Some(&s1));
    assert_eq!(context_note(&stuck, &s1, 90.0, &limits, now), None);
}

#[tokio::test]
async fn one_note_per_session_when_a_turn_ends_at_the_line() {
    let mut rig = Rig::new().await;
    spawn_handover_watch(rig.service.clone(), rig.cancel.clone());
    // Below the line: no note.
    rig.share("s1", 599).await;
    rig.turn("s1").await;
    // At the line: the first note.
    rig.share("s1", 600).await;
    rig.turn("s1").await;
    // The same session again, higher: no second note.
    rig.share("s1", 700).await;
    rig.turn("s1").await;
    // A session no agent is bound to: no note.
    let mut other = SessionDomain::new(
        SessionId::new("other"),
        AgentType::GeneralPurpose,
        Model::Unknown,
    );
    other.harness = Harness::Pi;
    rig.registry.register(other).await.unwrap();
    rig.share("other", 900).await;
    rig.turn("other").await;
    // The note is for the agent bound to the session when the watcher looks,
    // so the worker's first note is awaited before the worker moves on.
    let first = rig.next("msg.sent").await;
    // The worker in a new session (after a clear): a new note.
    rig.bind("worker", "s2", "%1").await;
    rig.share("s2", 650).await;
    rig.turn("s2").await;
    // A share that is reported after the turn's end still counts, and the
    // lead's note goes to the owner.
    rig.turn("lead-1").await;
    rig.share("lead-1", 600).await;

    // The watcher reads these in order, so the three notes below, with no
    // other between them, are all that the sequence above produced.
    let mut notes = Vec::new();
    for note in [
        first,
        rig.next("msg.sent").await,
        rig.next("msg.sent").await,
    ] {
        notes.push((
            note.body["to"].as_str().unwrap().to_owned(),
            note.body["body"].as_str().unwrap().to_owned(),
        ));
    }
    let text = |agent: &str, share: u32| {
        format!(
            "agent p/{agent} is at {share}% of its context (line 60%). \
             Hand it over: atm agent handover p/{agent}"
        )
    };
    assert_eq!(
        notes,
        [
            ("p/lead".to_owned(), text("worker", 60)),
            ("p/lead".to_owned(), text("worker", 65)),
            ("owner".to_owned(), text("lead", 60)),
        ]
    );
}

fn line_note(agent: &str, share: u32) -> String {
    format!(
        "agent p/{agent} is at {share}% of its context (line 60%). \
         Hand it over: atm agent handover p/{agent}"
    )
}

/// The next `count` notes, as (to, body). The watcher reads registry events
/// in order, so these are the first notes the steps before them produced.
async fn notes(rig: &mut Rig, count: usize) -> Vec<(String, String)> {
    let mut notes = Vec::new();
    for _ in 0..count {
        let note = rig.next("msg.sent").await;
        notes.push((
            note.body["to"].as_str().unwrap().to_owned(),
            note.body["body"].as_str().unwrap().to_owned(),
        ));
    }
    notes
}

#[tokio::test]
async fn a_share_at_the_line_is_not_noted_while_the_turn_runs() {
    let mut rig = Rig::new().await;
    spawn_handover_watch(rig.service.clone(), rig.cancel.clone());
    // The worker has ended a turn, then works again and crosses the line
    // inside that turn.
    rig.turn("s1").await;
    rig.report("s1", LifecycleEvent::WorkingStart).await;
    rig.share("s1", 700).await;
    // Meanwhile the lead's turn ends above the line: its note comes first,
    // which shows that the worker's share was seen and not noted.
    rig.turn("lead-1").await;
    rig.share("lead-1", 600).await;
    // The worker's turn ends: now it is noted.
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(
        notes(&mut rig, 2).await,
        [
            ("owner".to_owned(), line_note("lead", 60)),
            ("p/lead".to_owned(), line_note("worker", 70)),
        ]
    );
}

#[tokio::test]
async fn an_idle_session_is_not_noted_before_a_turn_has_ended_in_it() {
    let mut rig = Rig::new().await;
    spawn_handover_watch(rig.service.clone(), rig.cancel.clone());
    // The worker's session is first seen idle and above the line, as after
    // a daemon restart: updates arrive, and no turn has ended.
    rig.share("s1", 700).await;
    rig.share("s1", 710).await;
    // The lead's note comes first, which shows that those updates were seen
    // and not noted.
    rig.turn("lead-1").await;
    rig.share("lead-1", 600).await;
    // A turn ends in the worker's session: now it is noted.
    rig.turn("s1").await;
    assert_eq!(
        notes(&mut rig, 2).await,
        [
            ("owner".to_owned(), line_note("lead", 60)),
            ("p/lead".to_owned(), line_note("worker", 71)),
        ]
    );
}

// Break caught: preflight itself sends, before a retained owner exists.
#[tokio::test]
async fn admission_preflight_leaves_both_writes_to_the_retained_owner() {
    let mut rig = Rig::new().await;
    let admitted = rig
        .service
        .admit(
            HandoverParams {
                caller_server: None,
                respawn: false,
                agent: id("worker"),
                timeout_ms: 600_000,
            },
            owner(),
            Box::pin(std::future::pending()),
            None,
            None,
        )
        .await
        .ok()
        .unwrap();
    assert!(rig.kinds().is_empty(), "preflight queued a save request");
    drop(admitted);
    assert!(rig.state().await.messages().next().is_none());
}

#[tokio::test]
async fn an_admitted_save_requires_its_still_ready_session_at_commit() {
    for clear in [true, false] {
        let mut rig = Rig::new().await;
        let mut gate = rig.gate(AdmissionWrite::Queue);
        let (_deadline, call) = rig.start("worker", owner());
        let send = gate.take().await; // Admission saw s1; the writer hasn't seen the send.
        let expected = if clear {
            rig.run(OrgCommand::Clear {
                agent_id: id("worker"),
            })
            .await;
            rig.bind("worker", "s2", "%1").await;
            (atm_org::AgentStatus::Ready, "s2")
        } else {
            rig.run(OrgCommand::Revalidate {
                agent_id: id("worker"),
            })
            .await;
            (atm_org::AgentStatus::Starting, "s1")
        };
        let (reply, receipt) = commit_held_save(&rig.org, send).await;
        // Inspect the committed inbox before the job can observe the rebind and cancel.
        let state = rig.state().await;
        let agent = state.agent(&id("worker")).unwrap();
        assert_eq!(
            (agent.status, agent.session_id.clone()),
            (expected.0, Some(expected.1.into()))
        );
        assert!(
            state.messages().next().is_none(),
            "superseded handover queued a save: {:?}",
            state.messages().next().map(|m| (m.id, m.status))
        );
        reply.send(receipt).unwrap();
        let (code, reason) = refusal(answer(call).await);
        assert_eq!(code, error_code::REFUSED);
        assert!(reason.starts_with("superseded:"), "{reason}");
        assert!(!rig.kinds().iter().any(|k| k == "agent.save_requested"));
        assert!(rig.cleared.try_recv().is_err());
    }
}

// Break caught: caller cancellation drops either admission write or releases Running.
#[tokio::test]
async fn admission_writes_survive_caller_loss_between_queue_and_audit() {
    for caller in [owner(), from_pane("%1")] {
        let mut rig = Rig::new().await;
        let mut gate = rig.gate(AdmissionWrite::Queue);
        let (_deadline, call) = rig.start("worker", caller);
        let (reply, committed) = commit_held_save(&rig.org, gate.take().await).await;
        let request = MessageId::new(committed.as_ref().unwrap().as_ref().unwrap()[0].seq);
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(
            !reply.is_closed(),
            "caller loss dropped the admission write's waiter"
        );
        let (_deadline, competing) = rig.start("worker", owner());
        assert_eq!(refusal(answer(competing).await).0, error_code::CONFLICT);
        assert!(rig.cleared.try_recv().is_err());
        assert!(
            reply.send(committed).is_ok(),
            "retained queue reply was lost"
        );
        assert_eq!(rig.requested().await, request);
        rig.deliver(request, "s1", "%1").await;
        std::fs::write(rig.memory("worker"), "saved after disconnect").unwrap();
        rig.report("s1", LifecycleEvent::Idle).await;
        assert_eq!(
            tokio::time::timeout(GUARD, rig.cleared.recv())
                .await
                .unwrap(),
            Some(id("worker"))
        );
        gate.finish(&mut rig).await;
        assert!(rig.cleared.try_recv().is_err(), "cleared more than once");
        let note = rig.next("msg.sent").await;
        assert_eq!(note.body["to"], "p/lead");
        assert!(note.body["body"]
            .as_str()
            .unwrap()
            .contains("clear confirmed; resume not confirmed"));
    }
}

// Break caught: an audit error hides an existing request, clears anyway, or is reported twice.
#[tokio::test]
async fn admission_failed_audit_reports_the_existing_request_without_clearing() {
    for own in [false, true] {
        for lost in [false, true] {
            let mut rig = Rig::new().await;
            let mut gate = rig.gate(AdmissionWrite::Audit);
            let caller = if own { from_pane("%1") } else { owner() };
            let (_deadline, call) = rig.start("worker", caller);
            let super::Request::Execute { command, reply, .. } = gate.take().await else {
                panic!("not a write")
            };
            let OrgCommand::SaveRequested {
                message_id: request,
                ..
            } = command.as_ref()
            else {
                panic!("not a save audit")
            };
            let request = *request;
            assert!(!call.is_finished(), "Started was returned before the audit");
            // Even a completed save cannot clear without confirmed admission.
            rig.deliver(request, "s1", "%1").await;
            std::fs::write(rig.memory("worker"), "saved while audit held").unwrap();
            rig.report("s1", LifecycleEvent::Idle).await;
            rig.kinds();
            assert!(rig.cleared.try_recv().is_err());
            let waiting = if lost {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
                None
            } else {
                Some(call)
            };
            assert!(!reply.is_closed(), "caller loss dropped the audit waiter");
            assert!(reply.send(Err(super::OrgServiceError::Timeout)).is_ok());
            if let Some(waiting) = waiting {
                assert_eq!(
                    refusal(answer(waiting).await),
                    (error_code::TIMEOUT.into(), audit_failure(request))
                );
            } else {
                let note = rig.next("msg.sent").await;
                assert_eq!(note.body["to"], "p/lead");
                assert_eq!(
                    note.body["body"],
                    format!(
                        "handover of p/worker did not complete: {}",
                        audit_failure(request)
                    )
                );
            }
            gate.finish(&mut rig).await;
            let state = rig.state().await;
            assert_eq!(
                state.message(&request).unwrap().status,
                DeliveryStatus::Delivered
            );
            assert_eq!(
                state
                    .messages()
                    .filter(|m| m.content.body.starts_with("handover of "))
                    .count(),
                usize::from(lost)
            );
            assert!(
                rig.cleared.try_recv().is_err(),
                "failed admission cleared the saved session"
            );
            assert!(!rig
                .kinds()
                .iter()
                .any(|kind| kind == "agent.saved" || kind == "agent.clear_requested"));
        }
    }
}

// Break caught: failed SaveRequested discards or duplicates an undelivered request on retry.
#[tokio::test]
async fn admission_failed_audit_keeps_an_open_request_for_retry() {
    let mut rig = Rig::new().await;
    let mut open = None;
    // Fail once on a new request and once on the reused request.
    for _ in 0..2 {
        let mut gate = rig.gate(AdmissionWrite::Audit);
        let (_deadline, call) = rig.start("worker", owner());
        let super::Request::Execute { command, reply, .. } = gate.take().await else {
            panic!("not a write")
        };
        let OrgCommand::SaveRequested {
            message_id: request,
            ..
        } = command.as_ref()
        else {
            panic!("not a save audit")
        };
        let request = *request;
        assert_eq!(
            *open.get_or_insert(request),
            request,
            "retry sent another request"
        );
        reply.send(Err(super::OrgServiceError::Timeout)).unwrap();
        assert_eq!(refusal(answer(call).await).1, audit_failure(request));
        assert_eq!(
            rig.state().await.message(&request).unwrap().status,
            DeliveryStatus::Queued
        );
        assert!(rig.cleared.try_recv().is_err());
        gate.finish(&mut rig).await;
    }
    let request = open.unwrap();
    let (_deadline, retry) = rig.start("worker", owner());
    assert_eq!(rig.requested().await, request);
    rig.deliver(request, "s1", "%1").await;
    std::fs::write(rig.memory("worker"), "retry saved").unwrap();
    rig.report("s1", LifecycleEvent::Idle).await;
    assert_eq!(answer(retry).await.unwrap().message_id, request);
    assert_eq!(
        rig.state().await.messages().count(),
        1,
        "retry duplicated the save request"
    );
}

// Break caught: a lost/empty queue receipt claims no message exists or permits a clear.
#[tokio::test]
async fn admission_unconfirmed_queue_is_reported_without_claiming_nothing_was_sent() {
    for empty in [false, true] {
        let mut rig = Rig::new().await;
        let mut gate = rig.gate(AdmissionWrite::Queue);
        let (_deadline, call) = rig.start("worker", owner());
        let (reply, committed) = commit_held_save(&rig.org, gate.take().await).await;
        let request = MessageId::new(committed.unwrap().unwrap()[0].seq);
        let (result, cause, code) = if empty {
            (
                Ok(Some(Vec::new())),
                "agent operation failed: the save request committed no event",
                error_code::INTERNAL,
            )
        } else {
            (
                Err(super::OrgServiceError::Timeout),
                "organisation request timed out; accepted work may still complete",
                error_code::TIMEOUT,
            )
        };
        reply.send(result).unwrap();
        assert_eq!(refusal(answer(call).await), (code.into(), format!(
            "could not confirm the save request for p/worker: {cause}; a request may be queued \
             or already delivered; nothing was cleared; inspect `atm inbox --for p/worker` before retrying"
        )));
        assert_eq!(
            rig.state().await.message(&request).unwrap().status,
            DeliveryStatus::Queued
        );
        assert!(rig.cleared.try_recv().is_err());
        assert!(!rig.kinds().contains(&"agent.save_requested".into()));
    }
}

// The handover watcher's tests use this file's rig.
// Re-check 218: queued context after a turn must not rewrite its line note.
#[tokio::test]
async fn a_post_turn_share_does_not_edit_its_line_note() {
    let mut rig = Rig::new().await;
    let mut snapshots = rig.gate_request(|r| matches!(r, super::Request::Snapshot(_)));
    spawn_handover_watch(rig.service.clone(), rig.cancel.clone());
    rig.turn("lead-1").await;
    let held = snapshots.take().await;
    rig.share("s1", 600).await;
    rig.turn("s1").await;
    rig.share("s1", 700).await;
    rig.org.submit(held).unwrap();
    assert_eq!(
        notes(&mut rig, 1).await,
        [("p/lead".to_owned(), line_note("worker", 60))]
    );
    rig.share("lead-1", 600).await;
    assert_eq!(
        notes(&mut rig, 1).await,
        [("owner".to_owned(), line_note("lead", 60))]
    );
}

#[path = "agent_auto_handover_tests.rs"]
mod auto;
