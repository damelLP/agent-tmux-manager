//! Real server startup, registered RPCs, and accepted-socket drain. Receipts
//! are held only after the real writer has answered; nothing in the listener,
//! dispatcher, decision worker or journal is replaced.
use super::{methods::*, *};
use crate::{
    control::reservation::{testing::ScriptedTmuxClient, PaneId, PaneInspection},
    eventlog::Envelope,
    org::{
        messages::MessageClock,
        task_notice_recovery::{transport_fixture as fixture, Pass},
        task_reminder::TEST_CLOCK,
        OrgHandle, TailParams,
    },
    registry::{RegistryActor, SessionEvent},
};

mod scheduler;

use atm_core::SessionId;
use atm_org::{
    Address, DecisionCommand, DecisionId, DecisionKind, DecisionRequest, OrgCommand, OwnerCommand,
    ProvisionalChoice, TaskActor, TaskBudget, TaskCommand, TaskCreated, TaskId, TaskKind,
    TaskMeasure,
};
use atm_protocol::{ClientMessage, DaemonMessage};
use chrono::Utc;
use serde_json::{json, Value};
use std::future::Future;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{advance, Instant},
};

pub(super) struct Probe {
    pub(super) recovery: OrgHandle,
    pub(super) started: mpsc::UnboundedSender<(Arc<MethodRouter>, watch::Receiver<Pass>)>,
    pub(super) admissions: mpsc::UnboundedSender<Admission>,
    pub(super) closed: mpsc::UnboundedSender<String>,
}

pub(super) struct Admission {
    pub(super) caller: String,
    pub(super) method: String,
    pub(super) scope: Option<ConnectionScope>,
    pub(super) end: Instant,
}

const HELD_FOR: Duration = Duration::from_millis(3125);

// The paused clock must not auto-advance while a real socket, child or disk
// operation returns. The wall clock only bounds a broken test.
async fn with_clock(test: impl Future<Output = ()>) {
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let (ready, held) = oneshot::channel();
    let mut guard = tokio::task::spawn_blocking(move || {
        ready.send(()).unwrap();
        let _ = finished.recv_timeout(Duration::from_secs(60));
    });
    held.await.unwrap();
    tokio::select! {
        () = test => {},
        _ = &mut guard => panic!("held-listener test failed to reach a barrier"),
    }
    drop(done);
    guard.await.unwrap();
}

struct Rig {
    dir: tempfile::TempDir,
    org: OrgHandle,
    services: MethodServices,
    stop: CancellationToken,
    control: JoinHandle<()>,
    registry: JoinHandle<()>,
    rows: broadcast::Sender<SessionEvent>,
    registered: TaskId,
    key: u64,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let org = OrgHandle::open(dir.path().join("state"), stop.child_token()).await;
        // Use the real registry actor without ambient process/git discovery.
        let (commands, receive) = mpsc::channel(100);
        let (rows, _) = broadcast::channel(128);
        let registry = tokio::spawn(RegistryActor::new(receive, rows.clone()).run());
        let mut services = MethodServices::new(RegistryHandle::new(commands, rows.clone()));
        services.org = org.clone();
        services.state_dir = dir.path().join("state");
        // Preserve the registered seats through ordinary startup reconciliation.
        // No foreground process or terminal input is needed for this fixture.
        let tmux = ScriptedTmuxClient::new();
        for (pane, agent) in [("%7", "p/worker"), ("%8", "p/chief"), ("%9", "p/other")] {
            let id = PaneId::parse(pane).unwrap();
            let inspection = PaneInspection::new(
                crate::tmux::test_pane(pane, 0),
                Some(agent.into()),
                false,
                false,
                None,
                0,
                0,
            );
            for _ in 0..4 {
                tmux.script_inspect(&id, Some(&inspection)).unwrap();
            }
        }
        let (control, control_task) = crate::control::service::spawn_control(
            Box::new(tmux),
            services.registry.clone(),
            org.clone(),
            stop.child_token(),
        );
        services.control = Some(control);
        let mut rig = Self {
            dir,
            org,
            services,
            stop,
            control: control_task,
            registry,
            rows,
            registered: "t1".parse().unwrap(),
            key: 0,
        };
        for command in [
            OrgCommand::RegisterProject {
                project_id: "p".parse().unwrap(),
                root: rig.dir.path().display().to_string(),
                move_root: false,
            },
            OrgCommand::Adopt {
                agent_id: "p/worker".parse().unwrap(),
                pane: "%7".into(),
                session_id: Some(SessionId::new("worker")),
            },
            OrgCommand::Adopt {
                agent_id: "p/chief".parse().unwrap(),
                pane: "%8".into(),
                session_id: None,
            },
            OrgCommand::Owner(OwnerCommand::SetRelay {
                by: Address::Owner,
                agent: Some("p/chief".parse().unwrap()),
            }),
        ] {
            rig.run(command).await;
        }
        rig.registered = rig.task("The frozen brief", Address::Owner, None).await;
        rig.key = fixture::seed_stamped_task(&rig.org, assign(&rig.registered, "p/chief")).await;
        rig
    }

    async fn run(&self, command: OrgCommand) -> Vec<Envelope> {
        self.org.execute(command, Utc::now()).await.unwrap()
    }

    async fn task(&self, title: &str, creator: Address, budget: Option<TaskBudget>) -> TaskId {
        let rows = self
            .run(OrgCommand::Task(TaskCommand::Create(TaskCreated {
                project_id: None,
                title: title.into(),
                kind: TaskKind::Work,
                creator,
                parent: None,
                judges: None,
                measure: TaskMeasure::Owner,
                budget,
                files: vec![],
                rests_on: None,
            })))
            .await;
        format!("t{}", rows[0].seq).parse().unwrap()
    }

    async fn decision(&self, provisional: bool) -> DecisionId {
        let rows = self
            .run(OrgCommand::Decision(DecisionCommand::Request(
                DecisionRequest {
                    requester: Address::Agent("p/worker".parse().unwrap()),
                    kind: DecisionKind::Policy,
                    title: "Choose approach".into(),
                    context: String::new(),
                    files: vec![],
                    options: vec!["small".into(), "large".into()],
                    recommended: Some("small".into()),
                    may_be_undone: true,
                    changes_intent: true,
                    deadline: None,
                },
            )))
            .await;
        let id = DecisionId::new(rows[0].seq);
        if provisional {
            self.run(OrgCommand::Decision(DecisionCommand::TakeProvisionally(
                ProvisionalChoice {
                    decision_id: id,
                    option: "small".into(),
                    by: Address::System,
                    relayed_by: None,
                },
            )))
            .await;
        }
        id
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("s.sock")
    }

    async fn start(&self) -> Running {
        let mut held = fixture::hold_wake_and_fence(&self.org, self.registered.clone());
        let (ready, mut started) = mpsc::unbounded_channel();
        let (admissions, entered) = mpsc::unbounded_channel();
        let (closed, finished) = mpsc::unbounded_channel();
        let server_stop = self.stop.child_token();
        let mut server =
            DaemonServer::with_services(self.socket(), self.services.clone(), server_stop.clone());
        server.task_probe = Some(Probe {
            recovery: held.recovery.clone(),
            started: ready,
            admissions,
            closed,
        });
        let clock = MessageClock::new(Instant::now(), Utc::now());
        let server =
            tokio::spawn(TEST_CLOCK.scope(clock, async move { server.run().await.unwrap() }));
        let (router, pass) = started.recv().await.unwrap();
        let wake = held.wake().await;
        assert_eq!(*pass.borrow(), Pass::Pending);
        // First phase is already durable, yet that receipt is not enough.
        let facts = self.facts(self.key).await;
        let post = facts
            .iter()
            .find(|row| {
                row.kind == "channel.posted" && row.body["task"] == self.registered.to_string()
            })
            .unwrap();
        assert_eq!(post.body["notice"], json!({"fact":self.key,"slot":0}));
        assert_eq!(facts.iter().filter(|row| row.kind == "msg.sent" && row.body["post"] == format!("m{}", post.seq)).count(), 1);
        Running {
            pass,
            router,
            entered,
            finished,
            wake: Some(wake),
            held,
            stop: server_stop,
            server,
        }
    }

    async fn facts(&self, after_seq: u64) -> Vec<Envelope> {
        self.org
            .tail(TailParams {
                after_seq,
                ..Default::default()
            })
            .await
            .unwrap()
    }

    async fn connection(&self, caller: &str) -> Client {
        let mut socket = Client(BufReader::new(
            UnixStream::connect(self.socket()).await.unwrap(),
        ));
        socket
            .send(ClientMessage::connect(Some(caller.into())))
            .await;
        assert!(matches!(
            socket.receive().await,
            DaemonMessage::Connected { .. }
        ));
        socket
    }

    async fn cleanup(self) {
        let socket = self.socket();
        self.stop.cancel();
        self.control.await.unwrap();
        drop(self.services);
        self.registry.await.unwrap();
        assert!(!socket.exists());
    }
}

struct Running {
    pass: watch::Receiver<Pass>,
    router: Arc<MethodRouter>,
    entered: mpsc::UnboundedReceiver<Admission>,
    finished: mpsc::UnboundedReceiver<String>,
    wake: Option<fixture::WakeReceipt>,
    held: fixture::Held,
    stop: CancellationToken,
    server: JoinHandle<()>,
}

impl Running {
    async fn entered(&mut self, caller: &str, method: &str, scoped: bool) -> Admission {
        let entry = self.entered.recv().await.unwrap();
        assert_eq!(
            (&*entry.caller, &*entry.method, entry.scope.is_some()),
            (caller, method, scoped)
        );
        assert_eq!(entry.end, Instant::now() + Duration::from_secs(2));
        entry
    }

    async fn finished(&mut self, caller: &str) {
        while self.finished.recv().await.as_deref().unwrap() != caller {}
    }

    async fn fence(&mut self) -> fixture::Receipt<bool> {
        tokio::select! {
            receipt = &mut self.held.fence => receipt.expect("real FIFO fence receipt"),
            pass = self.pass.wait_for(|pass| *pass != Pass::Pending) => {
                panic!("published {pass:?} without the last admitted receipt or FIFO fence")
            }
        }
    }

    async fn outcome(&mut self, expected: Pass) {
        assert_eq!(
            *self
                .pass
                .wait_for(|pass| *pass != Pass::Pending)
                .await
                .unwrap(),
            expected
        );
    }

    async fn cleanup(self) {
        self.stop.cancel();
        self.server.await.unwrap();
    }
}

struct Client(BufReader<UnixStream>);

impl Client {
    async fn send(&mut self, message: ClientMessage) {
        self.0
            .get_mut()
            .write_all(format!("{}\n", serde_json::to_string(&message).unwrap()).as_bytes())
            .await
            .unwrap();
    }

    async fn receive(&mut self) -> DaemonMessage {
        let mut line = String::new();
        assert_ne!(self.0.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn request(&mut self, method: &str, params: Value, pane: Option<&str>) {
        self.send(ClientMessage::request(
            method.into(),
            method.into(),
            params,
            pane.map(Into::into),
        ))
        .await;
    }

    async fn response(&mut self, method: &str) -> Value {
        let row = serde_json::to_value(self.receive().await).unwrap();
        assert_eq!(row["id"], method, "{row}");
        row
    }

    async fn get(&mut self, method: &str, params: Value) -> Value {
        self.request(method, params, None).await;
        let row = self.response(method).await;
        assert!(row.get("error").is_none(), "{row}");
        row["result"].clone()
    }

    async fn eof(&mut self) {
        let mut line = String::new();
        assert_eq!(self.0.read_line(&mut line).await.unwrap(), 0, "{line}");
    }
}

fn assign(task: &TaskId, agent: &str) -> TaskCommand {
    TaskCommand::Assign {
        task_id: task.clone(),
        agent_id: agent.parse().unwrap(),
        by: TaskActor {
            who: Address::Owner,
            manager_of: None,
        },
    }
}

fn assign_params(task: &TaskId) -> Value {
    json!({"task_id":task, "agent_id":"p/worker"})
}

fn unavailable(row: &Value) {
    assert_eq!(row["error"]["code"], "unavailable", "{row}");
    assert_eq!(
        row["error"]["message"], "task notice recovery is not ready",
        "{row}"
    );
}

// Breaks if the real assign/resolve registration bypasses the gate, a pending
// task write blocks reads, or peer loss/EOF/Disconnect retracts accepted work.
#[tokio::test(start_paused = true)]
async fn held_listener_drains_valid_task_writes_and_resolutions_once() {
    with_clock(async {
        let rig = Rig::new().await;
        let mut tasks = Vec::new();
        for title in ["unscoped", "full close", "half close", "disconnect"] {
            tasks.push(rig.task(title, Address::Owner, None).await);
        }
        let overrule = rig.decision(true).await;
        let relay = rig.decision(false).await;
        let confirm_id = rig.decision(true).await;
        let mut server = rig.start().await;
        advance(HELD_FOR).await;
        let mut reads = rig.connection("reads").await;
        assert!(reads.get("daemon.info", json!({})).await["methods"].is_array());
        for task in &tasks {
            assert_eq!(reads.get("task.get", json!({"task_id":task})).await["task"]["state"], "open");
        }
        assert_eq!(reads.get("decision.get", json!({"id":overrule})).await["decision"]["status"], "taken_provisionally");
        let log = reads.get("log.tail", json!({"after_seq":rig.key})).await;
        let brief = log.as_array().unwrap().iter().find(|row| row["kind"] == "channel.posted" && row["body"]["task"] == rig.registered.to_string()).unwrap();
        let history = reads.get("channel.history", json!({"channel":brief["body"]["channel"]})).await;
        assert!(history["posts"].as_array().unwrap().iter().any(|post| post["id"] == format!("m{}", brief["seq"]) && post["kind"] == "brief"));
        let cursor = rig.org.status().unwrap();
        let router = server.router.clone();
        let params = assign_params(&tasks[0]);
        let unscoped = tokio::spawn(async move {
            router.call(CallContext { client_id: CallerId("unscoped".into()), from_pane: None }, "task.assign", params).await
        });
        server.entered("unscoped", "task.assign", false).await;
        let mut full = rig.connection("full").await;
        full.request("task.assign", assign_params(&tasks[1]), None).await;
        let mut gone = server.entered("full", "task.assign", true).await.scope.unwrap();
        drop(full);
        gone.wait_closed().await;
        let mut half = rig.connection("half").await;
        half.request("task.assign", assign_params(&tasks[2]), None).await;
        server.entered("half", "task.assign", true).await;
        half.0.get_mut().shutdown().await.unwrap();
        let mut disconnect = rig.connection("disconnect").await;
        disconnect.request("task.assign", assign_params(&tasks[3]), None).await;
        server.entered("disconnect", "task.assign", true).await;
        disconnect.send(ClientMessage::disconnect()).await;
        let mut resolutions = Vec::new();
        for (caller, params, pane, status) in [
            ("overrule", json!({"id":overrule,"option":"large"}), None, "overruled"),
            ("relay", json!({"id":relay,"option":"small","relay":true}), Some("%8"), "taken_provisionally"),
            ("confirm", json!({"id":confirm_id,"option":"small","relay":true,"confirm":true,"note":"Small, please"}), Some("%8"), "resolved"),
        ] {
            let mut client = rig.connection(caller).await;
            client.request("decision.resolve", params, pane).await;
            server.entered(caller, "decision.resolve", true).await;
            resolutions.push((client, status));
        }
        assert_eq!(*server.pass.borrow(), Pass::Pending);
        assert!(rig.facts(cursor).await.iter().all(|row| row.kind != "task.assigned" && !matches!(row.kind.as_str(), "decision.overruled" | "decision.resolved" | "decision.taken_provisionally")));
        advance(Duration::from_secs(1)).await;
        // Lose the latest receipt after the writer really processed the wake;
        // an earlier post receipt must not open the gate.
        drop(server.wake.take().unwrap());
        let fence = server.fence().await;
        assert!(*fence.value());
        assert_eq!(*server.pass.borrow(), Pass::Pending);
        fence.release();
        server.outcome(Pass::Incomplete).await;
        assert_eq!(unscoped.await.unwrap().unwrap()["changed"], true);
        for mut client in [half, disconnect] {
            let row = client.response("task.assign").await;
            assert_eq!(row["result"]["changed"], true, "{row}");
            client.eof().await;
        }
        for (mut client, status) in resolutions {
            let row = client.response("decision.resolve").await;
            assert_eq!(row["result"]["decision"]["status"], status, "{row}");
        }
        server.finished("full").await;
        server.cleanup().await;
        let facts = rig.facts(cursor).await;
        for task in &tasks {
            assert_eq!(facts.iter().filter(|row| row.kind == "task.assigned" && row.body["task_id"] == task.to_string()).count(), 1, "{task}");
        }
        for kind in ["decision.overruled", "decision.taken_provisionally", "decision.resolved"] {
            assert_eq!(facts.iter().filter(|row| row.kind == kind).count(), 1, "{kind}");
        }
        rig.cleanup().await;
    }).await;
}

// Breaks if an expired request is admitted at equality or retained work can
// append after a later opening, including when no response can reach a peer.
#[tokio::test(start_paused = true)]
async fn held_listener_expired_accepted_requests_never_append() {
    with_clock(async {
        for overdue in [Duration::ZERO, Duration::from_millis(125)] {
            let rig = Rig::new().await;
            let mut tasks = Vec::new();
            for title in ["full close", "half close", "disconnect", "live"] {
                tasks.push(rig.task(title, Address::Owner, None).await);
            }
            let mut server = rig.start().await;
            let cursor = rig.org.status().unwrap();
            let mut peers = Vec::new();
            for (who, task) in ["full", "half", "disconnect", "live"]
                .into_iter()
                .zip(&tasks)
            {
                let mut client = rig.connection(who).await;
                client
                    .request("task.assign", assign_params(task), None)
                    .await;
                let entry = server.entered(who, "task.assign", true).await;
                assert_eq!(entry.end, Instant::now() + Duration::from_secs(2));
                match who {
                    "full" => {
                        let mut scope = entry.scope.unwrap();
                        drop(client);
                        scope.wait_closed().await;
                    }
                    "half" => {
                        client.0.get_mut().shutdown().await.unwrap();
                        peers.push((who, client));
                    }
                    "disconnect" => {
                        client.send(ClientMessage::disconnect()).await;
                        peers.push((who, client));
                    }
                    _ => peers.push((who, client)),
                }
            }
            assert!(!rig
                .facts(cursor)
                .await
                .iter()
                .any(|row| row.kind == "task.assigned"));
            advance(Duration::from_secs(2) + overdue).await;
            assert_eq!(*server.pass.borrow(), Pass::Pending);
            server.wake.take().unwrap().release();
            server.outcome(Pass::Finished).await;
            for (who, mut client) in peers {
                unavailable(&client.response("task.assign").await);
                if who != "live" {
                    client.eof().await;
                }
            }
            server.finished("full").await;
            let can_write = rig.task("after release", Address::Owner, None).await;
            let mut client = rig.connection("after").await;
            assert_eq!(
                client.get("task.assign", assign_params(&can_write)).await["changed"],
                true
            );
            server.cleanup().await;
            let facts = rig.facts(cursor).await;
            let assignments: Vec<_> = facts
                .iter()
                .filter(|row| row.kind == "task.assigned")
                .collect();
            assert_eq!(assignments.len(), 1, "{assignments:?}");
            assert_eq!(assignments[0].body["task_id"], can_write.to_string());
            rig.cleanup().await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_requested_before_bind_does_not_pay_owed_notices() {
    with_clock(async {
        let rig = Rig::new().await;
        let (ready, mut started) = mpsc::unbounded_channel();
        let stop = rig.stop.child_token();
        let mut server =
            DaemonServer::with_services(rig.socket(), rig.services.clone(), stop.clone());
        server.task_probe = Some(Probe {
            recovery: rig.org.clone(),
            started: ready,
            admissions: mpsc::unbounded_channel().0,
            closed: mpsc::unbounded_channel().0,
        });
        assert!(!rig.socket().exists());
        stop.cancel();
        let clock = MessageClock::new(Instant::now(), Utc::now());
        TEST_CLOCK.scope(clock, server.run()).await.unwrap();
        drop(server);
        let (_, pass) = started.try_recv().unwrap();
        assert_eq!(*pass.borrow(), Pass::Cancelled);
        assert!(!pass.borrow().admits());
        // Startup reconciliation may add ordinary system notes, not this task's wake.
        let task = rig.registered.to_string();
        assert!(rig
            .facts(rig.key)
            .await
            .iter()
            .all(|row| row.body["task"] != task));
        assert_eq!(
            rig.org
                .snapshot()
                .await
                .unwrap()
                .owed_notices(None, None)
                .count(),
            1
        );
        rig.cleanup().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
#[ignore = "requires the absolute path of the exact-head ATM CLI in the developer seal"]
async fn held_listener_is_usable_by_real_cli() {
    with_clock(async {
        let rig = Rig::new().await;
        let mut server = rig.start().await;
        advance(HELD_FOR).await;
        let cli = PathBuf::from(
            std::env::var_os("F2_HELD_ATM").expect("set F2_HELD_ATM in the developer seal"),
        );
        assert!(cli.is_absolute() && cli.is_file());
        let result = tokio::process::Command::new(cli)
            .args([
                "task",
                "get",
                &rig.registered.to_string(),
                "--format",
                "json",
            ])
            .env("ATM_SOCKET", rig.socket())
            .env("ATM_STATE_DIR", rig.dir.path().join("state"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let read: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(read["task"]["title"], "The frozen brief");
        assert_eq!(*server.pass.borrow(), Pass::Pending);
        assert!(server.entered.try_recv().is_err(), "CLI read is not gated");
        server.wake.take().unwrap().release();
        server.outcome(Pass::Finished).await;
        server.cleanup().await;
        rig.cleanup().await;
    })
    .await;
}
