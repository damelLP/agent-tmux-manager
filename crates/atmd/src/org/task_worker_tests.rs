//! Worker ownership and partial-write contracts; gates are events, not delays.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::server::methods::{CallerId, CallerPane};
use atm_org::{OrgCommand, TaskCreated, TaskMeasure, TaskVerdict, TaskVerdictGiven};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[path = "task_worker_durable_tests.rs"]
mod durable;

// Each independent worker probe gets a reader; shared-slot behavior is tested
// through TaskHandle clones above the same real retained mutation worker.
async fn execute_mutation<F, E, EF>(
    org: OrgHandle,
    caller: CallContext,
    make: F,
    mut send: E,
) -> Result<MutationResult, TaskError>
where
    F: FnOnce(TaskActor) -> TaskCommand,
    E: FnMut(MessageContent) -> EF,
    EF: Future<Output = Result<MessageId, TaskError>>,
{
    execute_mutation_keyed(org, caller, make, move |content, _| send(content)).await
}

async fn execute_mutation_keyed<F, E, EF>(
    org: OrgHandle,
    caller: CallContext,
    make: F,
    send: E,
) -> Result<MutationResult, TaskError>
where
    F: FnOnce(TaskActor) -> TaskCommand,
    E: FnMut(MessageContent, Option<NoticeKey>) -> EF,
    EF: Future<Output = Result<MessageId, TaskError>>,
{
    super::execute_mutation(org, caller, ReportingFiles::default(), make, send).await
}

async fn reporting_org() -> (tempfile::TempDir, OrgHandle, TaskId, CancellationToken) {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().join("state"), cancel.clone()).await;
    for project in ["alpha", "beta", "gamma"] {
        let root = dir.path().join(project);
        std::fs::create_dir_all(root.join(".atm/roles")).unwrap();
        std::fs::write(root.join(".atm/project.toml"), format!("id='{project}'\n")).unwrap();
        org.execute(
            OrgCommand::RegisterProject {
                project_id: project.parse().unwrap(),
                root: root.to_str().unwrap().into(),
                move_root: false,
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
    for (id, pane, manager) in [
        ("alpha/worker", "%1", "lead"),
        ("alpha/lead", "%2", "gamma/chief"),
        ("gamma/chief", "%3", "owner"),
        ("beta/worker", "%4", "owner"),
    ] {
        org.execute(
            OrgCommand::Adopt {
                agent_id: id.parse().unwrap(),
                pane: pane.into(),
                session_id: None,
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let (project, name) = id.split_once('/').unwrap();
        std::fs::write(
            dir.path()
                .join(project)
                .join(format!(".atm/roles/{name}.md")),
            format!("+++\nharness='pi'\nmanager='{manager}'\n+++\nFixture\n"),
        )
        .unwrap();
    }
    // Gamma is a non-repository project folder, not a department.
    assert!(!dir.path().join("gamma/.git").exists());
    let events = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(created("Work".into()))),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let id: TaskId = format!("t{}", events.first().unwrap().seq).parse().unwrap();
    org.execute(
        OrgCommand::Task(TaskCommand::Assign {
            task_id: id.clone(),
            agent_id: "alpha/worker".parse().unwrap(),
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    (dir, org, id, cancel)
}

// Break caught: a manager fact read for one assignee authorizes a later holder.
#[tokio::test]
async fn manager_grant_does_not_follow_reassignment() {
    let (_dir, org, id, cancel) = reporting_org().await;
    let forward = org.clone();
    let task_id = id.clone();
    let result = execute_mutation(
        org.clone(),
        CallContext {
            from_pane: Some(CallerPane("%2".into())),
            ..caller()
        },
        move |by| {
            let (reply, _) = oneshot::channel();
            forward
                .submit(crate::org::Request::Execute {
                    command: Box::new(OrgCommand::Task(TaskCommand::Assign {
                        task_id: task_id.clone(),
                        agent_id: "beta/worker".parse().unwrap(),
                        by: TaskActor {
                            who: Address::Owner,
                            manager_of: None,
                        },
                    })),
                    now: chrono::Utc::now(),
                    caller_pane: None,
                    stamp_notices: false,
                    reply,
                })
                .unwrap();
            TaskCommand::SetState {
                task_id,
                state: TaskState::Cancelled,
                reason: None,
                by,
            }
        },
        |_| async { panic!("refused manager mutation must not enqueue") },
    )
    .await;
    assert!(matches!(
        result,
        Err(TaskError::Organisation(OrgServiceError::Refused(
            atm_org::Refusal::Task(atm_org::TaskRefusal::NotAllowed { .. })
        )))
    ));
    let state = org.snapshot().await.unwrap();
    let task = state.task(&id).unwrap();
    assert_eq!(task.agent_id, Some("beta/worker".parse().unwrap()));
    assert_eq!(task.state, TaskState::Assigned);
    assert_eq!(state.messages().count(), 0);
    cancel.cancel();
}

// Break caught: cancelled/hung readers multiply threads or prevent owner/creator mutations.
#[tokio::test]
async fn reporting_reader_slot_is_retained_and_shared_without_blocking_owner_or_creator() {
    use super::super::agent_context::detached_read;
    use std::{future::Future, task::Poll};
    let (dir, org, id, cancel) = reporting_org().await;
    let tasks = TaskHandle::new(org.clone());
    let files = tasks.files.clone();
    let slot = files.slot.clone();
    let (entered, entry) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let path = dir.path().join("alpha/.atm/roles/worker.md");
    let held = tokio::spawn(async move {
        detached_read(slot, &path, move || {
            entered.send(()).unwrap();
            released.recv().unwrap();
            Ok(())
        })
        .await
    });
    entry.await.unwrap();
    held.abort();
    assert!(held.await.unwrap_err().is_cancelled());
    assert!(
        files.slot.try_acquire().is_err(),
        "cancelled future released hung worker's slot"
    );
    let state = org.snapshot().await.unwrap();
    let first_files = tasks.clone().files;
    let second_files = tasks.clone().files;
    assert!(Arc::ptr_eq(&files.slot, &first_files.slot));
    assert!(Arc::ptr_eq(&files.slot, &second_files.slot));
    let mut first = Box::pin(first_files.manager_of(
        state.clone(),
        "alpha/lead".parse().unwrap(),
        "alpha/worker".parse().unwrap(),
    ));
    let mut second = Box::pin(second_files.manager_of(
        state,
        "alpha/lead".parse().unwrap(),
        "alpha/worker".parse().unwrap(),
    ));
    std::future::poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        assert!(second.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let owner = tasks
        .mutate(owner_caller(), move |by| TaskCommand::SetState {
            task_id: id,
            state: TaskState::Cancelled,
            reason: None,
            by,
        })
        .await
        .unwrap();
    assert!(owner.changed);
    let mut own = created("Creator task".into());
    own.creator = Address::Agent("alpha/lead".parse().unwrap());
    let events = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(own)),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let id: TaskId = format!("t{}", events.first().unwrap().seq).parse().unwrap();
    org.execute(
        OrgCommand::Task(TaskCommand::Assign {
            task_id: id.clone(),
            agent_id: "alpha/worker".parse().unwrap(),
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert!(
        tasks
            .mutate(
                CallContext {
                    from_pane: Some(CallerPane("%2".into())),
                    ..caller()
                },
                move |by| TaskCommand::SetState {
                    task_id: id,
                    state: TaskState::Cancelled,
                    reason: None,
                    by
                }
            )
            .await
            .unwrap()
            .changed
    );
    // Only in-memory slot waiters are live while the clock is paused.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    assert!(matches!(first.await, Err(TaskError::Refused(_))));
    assert!(matches!(second.await, Err(TaskError::Refused(_))));
    assert!(files.slot.try_acquire().is_err());
    tokio::time::resume();
    release.send(()).unwrap();
    drop(files.slot.acquire().await.unwrap());
    assert_eq!(
        files
            .manager_of(
                org.snapshot().await.unwrap(),
                "alpha/lead".parse().unwrap(),
                "alpha/worker".parse().unwrap()
            )
            .await
            .unwrap(),
        Some("alpha/worker".parse().unwrap())
    );
    cancel.cancel();
}

fn caller() -> CallContext {
    CallContext {
        client_id: CallerId("worker-test".into()),
        from_pane: Some(CallerPane("%1".into())),
    }
}
fn created(title: String) -> TaskCreated {
    TaskCreated {
        project_id: None,
        title,
        kind: TaskKind::Work,
        creator: Address::Owner,
        parent: None,
        judges: None,
        measure: TaskMeasure::Owner,
        budget: None,
        files: vec![],
        rests_on: None,
    }
}
async fn org() -> (tempfile::TempDir, OrgHandle, CancellationToken) {
    let (dir, org, cancel, _) = org_with_origin(None).await;
    (dir, org, cancel)
}

async fn org_with_origin(
    base: Option<u64>,
) -> (tempfile::TempDir, OrgHandle, CancellationToken, TaskId) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(base) = base {
        crate::eventlog::init_journal(dir.path(), base).unwrap();
    }
    std::fs::create_dir_all(dir.path().join(".atm/roles")).unwrap();
    std::fs::write(
        dir.path().join(".atm/roles/worker.md"),
        "+++\nharness='pi'\nmanager='lead'\n+++\nSynthetic role\n",
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    for command in [
        OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: dir.path().to_str().unwrap().into(),
            move_root: false,
        },
        OrgCommand::Adopt {
            agent_id: "p/worker".parse().unwrap(),
            pane: "%1".into(),
            session_id: None,
        },
    ] {
        org.execute(command, chrono::Utc::now()).await.unwrap();
    }
    let committed = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(created("Work".into()))),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let task = format!("t{}", committed.first().unwrap().seq)
        .parse()
        .unwrap();
    (dir, org, cancel, task)
}
fn assign(_: TaskActor) -> TaskCommand {
    TaskCommand::Assign {
        task_id: "t3".parse().unwrap(),
        agent_id: "p/worker".parse().unwrap(),
        by: TaskActor {
            who: Address::Owner,
            manager_of: None,
        },
    }
}

fn owner_caller() -> CallContext {
    CallContext {
        from_pane: None,
        ..caller()
    }
}
fn verdict(by: TaskActor, verdict: TaskVerdict) -> TaskCommand {
    TaskCommand::Verdict {
        task_id: "t3".parse().unwrap(),
        verdict,
        review_task: None,
        note: None,
        by,
    }
}
async fn verdict_org() -> (tempfile::TempDir, OrgHandle, CancellationToken) {
    let rig = org().await;
    for command in [
        assign(TaskActor {
            who: Address::Owner,
            manager_of: None,
        }),
        TaskCommand::Submit {
            task_id: "t3".parse().unwrap(),
            what: TaskSubmission::Plan,
            files: vec![],
            by: TaskActor {
                who: "p/worker".parse().unwrap(),
                manager_of: None,
            },
        },
    ] {
        rig.1
            .execute(OrgCommand::Task(command), chrono::Utc::now())
            .await
            .unwrap();
    }
    rig
}
fn verdict_snapshot(wanted: TaskState, assigned: bool) -> OrgState {
    let mut state = OrgState::default();
    let now = chrono::Utc::now();
    for (seq, event) in [
        OrgEvent::ProjectRegistered {
            project_id: "p".parse().unwrap(),
            root: "/p".into(),
        },
        OrgEvent::AgentAdopted {
            agent_id: "p/worker".parse().unwrap(),
            pane: "%1".into(),
            session_id: None,
        },
        OrgEvent::TaskCreated(created("Work".into())),
    ]
    .into_iter()
    .enumerate()
    {
        state.apply(seq as u64 + 1, now, &event).unwrap();
    }
    if assigned {
        fold_composer_prefix(
            &mut state,
            4,
            now,
            &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
                owes: vec![],
                task_id: "t3".parse().unwrap(),
                agent_id: "p/worker".parse().unwrap(),
                by: Address::Owner,
            }),
        );
    }
    fold_composer_prefix(
        &mut state,
        5,
        now,
        &OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
            owes: vec![],
            task_id: "t3".parse().unwrap(),
            state: wanted,
            reason: None,
            by: Address::Owner,
        }),
    );
    state
}
fn verdict_fact(verdict: TaskVerdict) -> TaskVerdictGiven {
    TaskVerdictGiven {
        owes: vec![],
        task_id: "t3".parse().unwrap(),
        verdict,
        review_task: None,
        note: None,
        by: Address::Owner,
    }
}

// Break caught: a late actor receipt is discarded, losing the brief/report/answer/notice forever.
#[tokio::test(start_paused = true)]
async fn slow_actor_retains_assignment_brief() {
    late_actor_message(
        TaskState::Open,
        assign,
        owner_caller(),
        TaskState::Assigned,
        "p/worker",
        MessageKind::Brief,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn slow_actor_retains_submission_report() {
    late_actor_message(
        TaskState::Assigned,
        |by| TaskCommand::Submit {
            task_id: "t3".parse().unwrap(),
            what: TaskSubmission::Plan,
            files: vec![],
            by,
        },
        caller(),
        TaskState::Submitted,
        "owner",
        MessageKind::Report,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn slow_actor_retains_changes_requested_answer() {
    late_actor_message(
        TaskState::Submitted,
        |by| verdict(by, TaskVerdict::ChangesRequested),
        owner_caller(),
        TaskState::ChangesRequested,
        "p/worker",
        MessageKind::Answer,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn slow_actor_retains_accepted_plan_answer() {
    late_actor_message(
        TaskState::Submitted,
        |by| verdict(by, TaskVerdict::Accepted),
        owner_caller(),
        TaskState::Working,
        "p/worker",
        MessageKind::Answer,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn slow_actor_retains_invalidation_notice() {
    late_actor_message(
        TaskState::Assigned,
        |by| TaskCommand::SetState {
            task_id: "t3".parse().unwrap(),
            state: TaskState::Cancelled,
            reason: None,
            by,
        },
        owner_caller(),
        TaskState::Cancelled,
        "p/worker",
        MessageKind::Note,
    )
    .await;
}

async fn late_actor_message(
    before: TaskState,
    make: fn(TaskActor) -> TaskCommand,
    caller: CallContext,
    wanted: TaskState,
    to: &str,
    kind: MessageKind,
) {
    use crate::{eventlog::Envelope, org::Request};
    use tokio::sync::{broadcast, watch};

    let mut state = verdict_snapshot(before, before != TaskState::Open);
    if before == TaskState::Submitted {
        fold_composer_prefix(
            &mut state,
            6,
            chrono::Utc::now(),
            &OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
                owes: vec![],
                task_id: "t3".parse().unwrap(),
                what: TaskSubmission::Plan,
                files: vec![],
                by: "p/worker".parse().unwrap(),
            }),
        );
    }
    let (requests, receive) = mpsc::channel(64);
    let (health, status) = watch::channel(Ok(6));
    let (committed, _) = broadcast::channel(32);
    let cancel = CancellationToken::new();
    let (entered, mut entry) = mpsc::unbounded_channel();
    let mut seq = 6;
    let actor = tokio::spawn(crate::org::actor::run(
        state,
        receive,
        health,
        committed.clone(),
        cancel.clone(),
        move |envelope: Envelope| {
            seq += 1;
            let seq = seq;
            let gate = if envelope.kind == "control.sent" {
                let (release, gate) = oneshot::channel();
                entered.send(release).unwrap();
                Some(gate)
            } else {
                None
            };
            async move {
                if let Some(gate) = gate {
                    // Match the production append bound, including queue admission.
                    tokio::time::timeout(Duration::from_secs(5), gate)
                        .await
                        .expect("predecessor append exceeded its own deadline")
                        .unwrap();
                }
                Ok(seq)
            }
        },
    ));
    let org = OrgHandle {
        requests,
        health: status,
        committed,
        reads: None,
    };
    let tasks = TaskHandle::new(org.clone());
    let workers = tasks.workers.clone();
    let forward = org.clone();
    let calling = tasks.clone();
    let context = caller.clone();
    let call = tokio::spawn(async move {
        calling
            .mutate(context, move |by| {
                // The identity snapshot has completed. Queue finite actor work
                // ahead of the task command, not ahead of its caller lookup.
                for _ in 0..2 {
                    let (reply, _) = oneshot::channel();
                    forward
                        .submit(Request::Execute {
                            command: Box::new(OrgCommand::ControlSent(atm_org::ControlAudit {
                                pane: "%1".into(),
                                action: serde_json::json!({"test": "actor backlog"}),
                            })),
                            now: chrono::Utc::now(),
                            caller_pane: None,
                            stamp_notices: false,
                            reply,
                        })
                        .unwrap();
                }
                make(by)
            })
            .await
    });
    let first = entry.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(4)).await;
    first.send(()).unwrap();
    let second = entry.recv().await.unwrap();
    let error = call.await.unwrap().unwrap_err();
    assert_eq!(MethodError::from(error).0.code, "timeout");
    let retained = workers.clone().try_acquire_many_owned(64).is_err();
    second.send(()).unwrap();
    drop(workers.acquire_many(64).await.unwrap());

    let state = org.snapshot().await.unwrap();
    assert_eq!(state.task(&"t3".parse().unwrap()).unwrap().state, wanted);
    let messages: Vec<_> = state.messages().map(|m| m.content.clone()).collect();
    assert_eq!(messages.len(), 1, "late commit lost its automatic message");
    assert!(retained, "RPC timeout released the task worker early");
    let message = messages.first().unwrap();
    assert_eq!(message.to.to_string(), to);
    assert_eq!(message.kind, kind);
    assert_eq!(message.task.as_ref().unwrap().to_string(), "t3");

    let retry = tasks.mutate(caller, make).await;
    if wanted == TaskState::Working {
        // An accepted plan is already Working; another verdict is refused.
        assert!(matches!(
            retry,
            Err(TaskError::Organisation(OrgServiceError::Refused(_)))
        ));
    } else {
        let retry = retry.unwrap();
        assert!(!retry.changed);
        assert!(retry.notification.is_none());
    }
    assert_eq!(
        org.snapshot()
            .await
            .unwrap()
            .messages()
            .map(|m| m.content.clone())
            .collect::<Vec<_>>(),
        messages,
        "retry duplicated the automatic message"
    );
    cancel.cancel();
    actor.await.unwrap();
}

// Break caught: an identity snapshot, rather than the actor's actual before-image, routes revocation.
#[tokio::test]
async fn ownership_routing_uses_actor_beforeimage() {
    use crate::org::Request;
    let (_dir, real, cancel) = org().await;
    for (name, pane) in [("middle", "%2"), ("next", "%3")] {
        real.execute(
            OrgCommand::Adopt {
                agent_id: format!("p/{name}").parse().unwrap(),
                pane: pane.into(),
                session_id: None,
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
    real.execute(
        OrgCommand::Task(assign(TaskActor {
            who: Address::Owner,
            manager_of: None,
        })),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let (requests, mut receive) = mpsc::channel(8);
    let proxy = OrgHandle {
        requests,
        ..real.clone()
    };
    let (entered, entry) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let forward = real.clone();
    let forwarding = tokio::spawn(async move {
        let mut pause = Some((entered, gate));
        while let Some(request) = receive.recv().await {
            if matches!(&request, Request::Execute { command, .. } if matches!(command.as_ref(), OrgCommand::Task(_)))
            {
                let (entered, gate) = pause.take().unwrap();
                entered.send(()).unwrap();
                gate.await.unwrap();
            }
            forward.submit(request).unwrap();
        }
    });
    let sender = real.clone();
    let call = tokio::spawn(execute_mutation_keyed(
        proxy,
        owner_caller(),
        |by| TaskCommand::Assign {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/next".parse().unwrap(),
            by,
        },
        move |content, key| enqueue(sender.clone(), content, key),
    ));
    entry.await.unwrap(); // identity snapshot has been read, task mutation has not reached the actor.
    real.execute(
        OrgCommand::Task(TaskCommand::Assign {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/middle".parse().unwrap(),
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    release.send(()).unwrap();
    let result = call.await.unwrap().unwrap();
    assert!(matches!(
        result.notification,
        Some(Notification::Queued { .. })
    ));
    let state = real.snapshot().await.unwrap();
    let audiences: Vec<_> = state
        .messages()
        .map(|m| (m.content.to.to_string(), m.content.kind))
        .collect();
    assert_eq!(
        audiences,
        [
            ("p/next".into(), MessageKind::Brief),
            ("p/middle".into(), MessageKind::Note)
        ],
        "missing actual previous-holder notice"
    );
    forwarding.await.unwrap();
    cancel.cancel();
}

// Characterizes crrv-B L1: comparing only before/post images cannot order
// independent fanouts. Moving composition to commit time would change the
// late-snapshot row, but would still leave the early-snapshot row's stale notes.
#[tokio::test]
async fn reassign_cycle_can_enqueue_old_brief_after_loss_notice() {
    use crate::org::Request;

    for compose_before_return in [true, false] {
        let (dir, real, cancel) = org().await;
        for command in [
            OrgCommand::Adopt {
                agent_id: "p/next".parse().unwrap(),
                pane: "%2".into(),
                session_id: None,
            },
            OrgCommand::Task(assign(TaskActor {
                who: Address::Owner,
                manager_of: None,
            })),
        ] {
            real.execute(command, chrono::Utc::now()).await.unwrap();
        }
        let (requests, mut receive) = mpsc::channel(8);
        let proxy = OrgHandle {
            requests,
            ..real.clone()
        };
        let (snapshot_entered, snapshot_entry) = oneshot::channel();
        let (snapshot_release, snapshot_gate) = oneshot::channel();
        let forward = real.clone();
        let forwarding = tokio::spawn(async move {
            let mut snapshots = 0;
            let mut pause = Some((snapshot_entered, snapshot_gate));
            while let Some(request) = receive.recv().await {
                if matches!(&request, Request::Snapshot(_)) {
                    snapshots += 1;
                    if snapshots == 2 {
                        let (entered, gate) = pause.take().unwrap();
                        entered.send(()).unwrap();
                        gate.await.unwrap();
                    }
                }
                forward.submit(request).unwrap();
            }
        });
        let (send_entered, send_entry) = oneshot::channel();
        let (send_release, send_gate) = oneshot::channel();
        let mut pause = Some((send_entered, send_gate));
        let sender = real.clone();
        let first = tokio::spawn(execute_mutation_keyed(
            proxy,
            owner_caller(),
            |by| TaskCommand::Assign {
                task_id: "t3".parse().unwrap(),
                agent_id: "p/next".parse().unwrap(),
                by,
            },
            move |content, key| {
                let pause = pause.take();
                let sender = sender.clone();
                async move {
                    if let Some((entered, gate)) = pause {
                        entered.send(content.clone()).unwrap();
                        gate.await.unwrap();
                    }
                    enqueue(sender, content, key).await
                }
            },
        ));
        snapshot_entry.await.unwrap(); // A→B is applied; composition has not read its snapshot.
        assert_eq!(real.status().unwrap(), 6);
        let mut snapshot_release = Some(snapshot_release);
        let mut send_entry = Some(send_entry);
        if compose_before_return {
            snapshot_release.take().unwrap().send(()).unwrap();
            assert_eq!(
                send_entry.take().unwrap().await.unwrap().to,
                "p/next".parse().unwrap()
            ); // The complete first fanout is composed, but no message is enqueued.
        }
        let sender = real.clone();
        let second = execute_mutation_keyed(
            real.clone(),
            owner_caller(),
            |by| TaskCommand::Assign {
                task_id: "t3".parse().unwrap(),
                agent_id: "p/worker".parse().unwrap(),
                by,
            },
            move |content, key| enqueue(sender.clone(), content, key),
        )
        .await
        .unwrap();
        assert!(second.changed);
        assert!(matches!(
            second.notification,
            Some(Notification::Queued { message_id }) if message_id == MessageId::new(9)
        ));
        if !compose_before_return {
            snapshot_release.take().unwrap().send(()).unwrap();
            assert_eq!(
                send_entry.take().unwrap().await.unwrap().to,
                "p/next".parse().unwrap()
            ); // Composition now sees A again and suppresses A's lost-binding note.
        }
        send_release.send(()).unwrap();
        let first = first.await.unwrap().unwrap();
        assert!(first.changed);
        assert!(matches!(
            first.notification,
            Some(Notification::Queued { message_id }) if message_id == MessageId::new(13)
        ));
        forwarding.await.unwrap();
        let state = real.snapshot().await.unwrap();
        let task = state.task(&"t3".parse().unwrap()).unwrap();
        assert_eq!(task.agent_id, Some("p/worker".parse().unwrap()));
        assert_eq!(task.state, TaskState::Assigned);

        let brief = "Task t3 assigned: Work\nInspect the task: atm task get t3\nNo brief file is attached; inspect the task before starting.";
        let note = "Task t3 changed: assigned.\nInspect current state and assignee: atm task get t3\nDo not continue obsolete work or resume/clear on this note alone.";
        let mut expected = vec![
            ("p/worker", MessageKind::Brief, brief),
            ("p/next", MessageKind::Note, note),
            ("p/next", MessageKind::Brief, brief),
        ];
        if compose_before_return {
            expected.push(("p/worker", MessageKind::Note, note));
        }
        let messages: Vec<_> = state.messages().collect();
        assert_eq!(messages.len(), expected.len());
        for (message, (to, kind, body)) in messages.into_iter().zip(expected) {
            assert_eq!(
                message.content,
                MessageContent {
                    delivery_notice: None,
                    from: Address::Owner,
                    to: to.parse().unwrap(),
                    kind,
                    body: body.into(),
                    attachments: vec![],
                    task: Some("t3".parse().unwrap()),
                    post: Some(MessageId::new(message.id.seq() - 1)),
                },
                "compose_before_return={compose_before_return}"
            );
        }
        compare_composer_history(durable::disk_facts(dir.path(), 0));
        cancel.cancel();
    }
}

// Break caught: automatic self messages unnecessarily queue another turn.
#[test]
fn automatic_self_brief_and_report_are_suppressed() {
    let now = "2026-01-15T12:00:00Z".parse().unwrap();
    for creator in ["alpha/worker", "owner", "system"] {
        let mut state = OrgState::default();
        for (seq, project) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
            state
                .apply(
                    seq as u64 + 1,
                    now,
                    &OrgEvent::ProjectRegistered {
                        project_id: project.parse().unwrap(),
                        root: format!("/{project}"),
                    },
                )
                .unwrap();
        }
        state
            .apply(
                4,
                now,
                &OrgEvent::AgentAdopted {
                    agent_id: "alpha/worker".parse().unwrap(),
                    pane: "%1".into(),
                    session_id: None,
                },
            )
            .unwrap();
        let mut body = created("Task".into());
        body.creator = creator.parse().unwrap();
        body.files = vec![atm_org::TaskFile {
            path: "brief.md".into(),
            kind: TaskFileKind::Brief,
            note: None,
        }];
        state.apply(5, now, &OrgEvent::TaskCreated(body)).unwrap();
        let assigned = OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            owes: vec![],
            task_id: "t5".parse().unwrap(),
            agent_id: "alpha/worker".parse().unwrap(),
            by: if creator == "alpha/worker" {
                creator.parse().unwrap()
            } else {
                Address::Owner
            },
        });
        fold_composer_prefix(&mut state, 6, now, &assigned);
        let brief = notification(&assigned, &state).unwrap();
        let submitted = OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
            owes: vec![],
            task_id: "t5".parse().unwrap(),
            what: TaskSubmission::Result,
            files: vec![atm_org::TaskFile {
                path: "report.md".into(),
                kind: TaskFileKind::Report,
                note: None,
            }],
            by: "alpha/worker".parse().unwrap(),
        });
        fold_composer_prefix(&mut state, 7, now, &submitted);
        let report = notification(&submitted, &state).unwrap();
        if creator == "alpha/worker" {
            assert!(brief.is_none(), "self brief was composed: {brief:?}");
            assert!(report.is_none(), "self report was composed: {report:?}");
        } else {
            let brief = brief.unwrap();
            let report = report.unwrap();
            assert_eq!(
                (brief.from.to_string(), brief.to.to_string(), brief.kind),
                ("owner".into(), "alpha/worker".into(), MessageKind::Brief)
            );
            assert_eq!(brief.attachments, ["brief.md"]);
            assert_eq!(
                (report.from.to_string(), report.to.to_string(), report.kind),
                ("alpha/worker".into(), "owner".into(), MessageKind::Report)
            );
            assert_eq!(report.attachments, ["report.md"]);
            assert_eq!(brief.task, Some("t5".parse().unwrap()));
            assert_eq!(report.task, brief.task);
        }
    }
}

// Break caught: partial fanout stops early/lies about queued truth, or waiter loss drops worker ownership.
#[tokio::test]
async fn partial_fanout_retains_worker_and_committed_truth() {
    for lost_waiter in [0, 1, 2] {
        // await, abort, timeout
        for failed in [0, 1] {
            let (_dir, org, cancel) = org().await;
            for (name, pane) in [("lead", "%2"), ("next", "%3")] {
                org.execute(
                    OrgCommand::Adopt {
                        agent_id: format!("p/{name}").parse().unwrap(),
                        pane: pane.into(),
                        session_id: None,
                    },
                    chrono::Utc::now(),
                )
                .await
                .unwrap();
            }
            org.execute(
                OrgCommand::Task(assign(TaskActor {
                    who: Address::Owner,
                    manager_of: None,
                })),
                chrono::Utc::now(),
            )
            .await
            .unwrap();
            let tasks = TaskHandle::new(org.clone());
            let workers = tasks.workers.clone();
            let sender = org.clone();
            let (entered, mut entry) = mpsc::unbounded_channel();
            let (done, finished) = oneshot::channel();
            let call = tokio::spawn(async move {
                let worker_org = tasks.org.clone();
                tasks
                    .run(async move {
                        let result = execute_mutation_keyed(
                            worker_org,
                            CallContext {
                                from_pane: Some(CallerPane("%2".into())),
                                ..caller()
                            },
                            |by| TaskCommand::Assign {
                                task_id: "t3".parse().unwrap(),
                                agent_id: "p/next".parse().unwrap(),
                                by,
                            },
                            move |content, key| {
                                let (release, gate) = oneshot::channel();
                                entered.send((content.clone(), release)).unwrap();
                                let sender = sender.clone();
                                async move {
                                    if gate.await.unwrap() {
                                        enqueue(sender, content, key).await
                                    } else {
                                        Err(TaskError::Organisation(OrgServiceError::Unavailable(
                                            "test send failed".into(),
                                        )))
                                    }
                                }
                            },
                        )
                        .await
                        .unwrap();
                        done.send(serde_json::to_value(result).unwrap()).unwrap();
                        Ok(())
                    })
                    .await
            });
            let (first, release) = entry.recv().await.unwrap();
            assert_eq!(first.to.to_string(), "p/next");
            assert!(workers.clone().try_acquire_many_owned(64).is_err());
            if lost_waiter == 1 {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
            } else if lost_waiter == 2 {
                tokio::time::pause(); // mutation is committed; only this in-memory gate is pending.
                assert!(matches!(call.await.unwrap(), Err(TaskError::Timeout)));
                tokio::time::resume();
            } else {
                // Retain the waiter; its detached JoinHandle still allows the worker to run.
                drop(call);
            }
            release.send(failed != 0).unwrap();
            for (index, audience) in [(1, "p/worker"), (2, "owner")] {
                let request = tokio::select! {
                    request = entry.recv() => request,
                    _ = workers.acquire_many(64) => panic!("fanout ended before {audience} was attempted"),
                };
                let (content, release) = request.expect("missing remaining invalidation send");
                assert_eq!(content.to.to_string(), audience);
                assert_eq!(content.kind, MessageKind::Note);
                assert!(workers.clone().try_acquire_many_owned(64).is_err());
                release.send(index != failed).unwrap();
            }
            let result = finished.await.unwrap();
            assert_eq!(result["changed"], true);
            assert_eq!(result["notification"]["status"], "unconfirmed");
            assert_eq!(result["notification"]["error"]["code"], "unavailable");
            let diagnostic = result["notification"]["error"]["message"].as_str().unwrap();
            assert!(diagnostic.contains(if failed == 0 { "p/next" } else { "p/worker" }));
            let state = org.snapshot().await.unwrap();
            assert_eq!(
                state
                    .task(&"t3".parse().unwrap())
                    .unwrap()
                    .agent_id
                    .as_ref()
                    .unwrap()
                    .to_string(),
                "p/next"
            );
            assert_eq!(state.messages().count(), 2);
            for message in state.messages() {
                assert!(
                    diagnostic.contains(&message.id.to_string()),
                    "lost queued ID: {diagnostic}"
                );
            }
            drop(workers.acquire_many_owned(64).await.unwrap());
            cancel.cancel();
        }
    }
}

// Break caught: a later failure overwrites the first error code or hides another failed/queued audience.
#[tokio::test]
async fn fanout_preserves_first_error_and_every_failed_audience() {
    let (_dir, org, cancel) = org().await;
    for (name, pane) in [("lead", "%2"), ("next", "%3")] {
        org.execute(
            OrgCommand::Adopt {
                agent_id: format!("p/{name}").parse().unwrap(),
                pane: pane.into(),
                session_id: None,
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
    org.execute(
        OrgCommand::Task(assign(TaskActor {
            who: Address::Owner,
            manager_of: None,
        })),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let sender = org.clone();
    let mut attempts = Vec::new();
    let result = execute_mutation_keyed(
        org.clone(),
        CallContext {
            from_pane: Some(CallerPane("%2".into())),
            ..caller()
        },
        |by| TaskCommand::Assign {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/next".parse().unwrap(),
            by,
        },
        |content, key| {
            attempts.push(content.to.to_string());
            let error = match attempts.len() {
                1 => Some(TaskError::Refused("first audience failed".into())),
                2 => Some(TaskError::Organisation(OrgServiceError::Unavailable(
                    "second audience failed".into(),
                ))),
                _ => None,
            };
            let sender = sender.clone();
            async move {
                match error {
                    Some(error) => Err(error),
                    None => enqueue(sender, content, key).await,
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, ["p/next", "p/worker", "owner"]);
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["changed"], true);
    assert_eq!(result["notification"]["status"], "unconfirmed");
    assert_eq!(
        result["notification"]["error"]["code"], "refused",
        "first failed send's code must survive later failures"
    );
    let diagnostic = result["notification"]["error"]["message"].as_str().unwrap();
    for audience in [
        "p/next (t3)",
        "p/worker (t3)",
        "first audience failed",
        "second audience failed",
    ] {
        assert!(
            diagnostic.contains(audience),
            "lost failed audience: {diagnostic}"
        );
    }
    let state = org.snapshot().await.unwrap();
    assert_eq!(state.messages().count(), 1);
    let queued = state.messages().next().unwrap();
    assert_eq!(queued.content.to, Address::Owner);
    assert!(diagnostic.contains(&queued.id.to_string()));
    cancel.cancel();
}

// Break caught: replay synthesizes a missing loss Note or repeats a completed one.
#[tokio::test]
async fn notice_only_prefix_and_completed_replay_do_not_fabricate_messages() {
    for complete in [false, true] {
        let (dir, org, cancel) = org().await;
        org.execute(
            OrgCommand::Task(assign(TaskActor {
                who: Address::Owner,
                manager_of: None,
            })),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let sender = org.clone();
        let (entered, entry) = oneshot::channel();
        let mut entered = Some(entered);
        let call = tokio::spawn(execute_mutation_keyed(
            org.clone(),
            owner_caller(),
            |by| TaskCommand::SetState {
                task_id: "t3".parse().unwrap(),
                state: TaskState::Cancelled,
                reason: None,
                by,
            },
            move |content, key| {
                let entered = entered.take().unwrap();
                let sender = sender.clone();
                async move {
                    entered.send(()).unwrap();
                    if complete {
                        enqueue(sender, content, key).await
                    } else {
                        std::future::pending::<Result<MessageId, TaskError>>().await
                    }
                }
            },
        ));
        tokio::select! {
            result = entry => result.expect("missing cancellation Note enqueue"),
            _ = org.requests.closed() => panic!("actor stopped"),
        }
        if complete {
            assert!(matches!(
                call.await.unwrap().unwrap().notification,
                Some(Notification::Queued { .. })
            ));
        } else {
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
        }
        let before = org.snapshot().await.unwrap();
        assert_eq!(before.messages().count(), usize::from(complete));
        assert_eq!(
            before.task(&"t3".parse().unwrap()).unwrap().state,
            TaskState::Cancelled
        );
        let next = tempfile::tempdir().unwrap();
        copy(dir.path(), next.path());
        compare_composer_history(durable::disk_facts(next.path(), 0));
        cancel.cancel();
        let stop = CancellationToken::new();
        let reopened = OrgHandle::open(next.path().into(), stop.clone()).await;
        assert_eq!(reopened.snapshot().await.unwrap(), before);
        stop.cancel();
    }
}

fn invalidation_context(
    base: u64,
    review_state: TaskState,
    assigned: bool,
    related: bool,
) -> (OrgState, TaskId, TaskId) {
    let mut state = verdict_snapshot(TaskState::Working, true);
    let now = chrono::Utc::now();
    let id: TaskId = format!("t{base}").parse().unwrap();
    let review: TaskId = format!("t{}", base + 4).parse().unwrap();
    let mut work = created("é".repeat(512));
    work.files = (0..40)
        .map(|n| atm_org::TaskFile {
            path: format!("old-{n}.md"),
            kind: TaskFileKind::Report,
            note: Some("é".repeat(8192)),
        })
        .collect();
    state
        .apply(base, now, &OrgEvent::TaskCreated(work))
        .unwrap();
    fold_composer_prefix(
        &mut state,
        base + 1,
        now,
        &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            owes: vec![],
            task_id: id.clone(),
            agent_id: "p/worker".parse().unwrap(),
            by: Address::Owner,
        }),
    );
    fold_composer_prefix(
        &mut state,
        base + 2,
        now,
        &OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
            owes: vec![],
            task_id: id.clone(),
            what: TaskSubmission::Result,
            files: vec![],
            by: "p/worker".parse().unwrap(),
        }),
    );
    state
        .apply(
            base + 3,
            now,
            &OrgEvent::AgentAdopted {
                agent_id: "p/reviewer".parse().unwrap(),
                pane: "%2".into(),
                session_id: None,
            },
        )
        .unwrap();
    let mut body = created("Review".into());
    body.kind = TaskKind::Review;
    body.judges = Some(if related {
        id.clone()
    } else {
        "t3".parse().unwrap()
    });
    state
        .apply(base + 4, now, &OrgEvent::TaskCreated(body))
        .unwrap();
    if assigned {
        fold_composer_prefix(
            &mut state,
            base + 5,
            now,
            &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
                owes: vec![],
                task_id: review.clone(),
                agent_id: "p/reviewer".parse().unwrap(),
                by: Address::Owner,
            }),
        );
    }
    fold_composer_prefix(
        &mut state,
        base + 6,
        now,
        &OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
            owes: vec![],
            task_id: review.clone(),
            state: review_state,
            reason: Some("é".repeat(8192)),
            by: Address::Owner,
        }),
    );
    state
        .apply(
            base + 7,
            now,
            &OrgEvent::TaskReviewStarted(atm_org::TaskReviewStarted {
                task_id: id.clone(),
                review_task: review.clone(),
                by: Address::Owner,
            }),
        )
        .unwrap();
    (state, id, review)
}

// Break caught: historical files/Unicode reasons overflow Notes, or superseded/current/unrelated work is woken.
#[test]
fn invalidation_bounds_and_supersession() {
    for base in [20, u64::MAX - 100] {
        let (mut state, id, review) = invalidation_context(base, TaskState::Working, true, true);
        let before = state.task(&id).unwrap().clone();
        let event = OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
            owes: vec![],
            task_id: id.clone(),
            state: TaskState::Cancelled,
            reason: Some("🙂".repeat(4096)),
            by: Address::Owner,
        });
        fold_composer_prefix(&mut state, base + 8, chrono::Utc::now(), &event);
        let notes = notifications(&event, Some(&before), &state).unwrap();
        assert_eq!(notes.len(), 2, "missing bounded live-review notice");
        assert_eq!(notes[0].task, Some(id.clone()));
        assert_eq!(notes[1].task, Some(review.clone()));
        for note in &notes {
            assert!(note.body.len() < 512);
            assert!(note.attachments.is_empty());
            assert!(!note.body.contains('é') && !note.body.contains('🙂'));
            assert!(note.body.contains(&format!("atm task get {id}")));
            validate_send(&SendParams {
                to: note.to.clone(),
                kind: note.kind,
                body: note.body.clone(),
                attachments: note.attachments.clone(),
                task: note.task.clone(),
            })
            .unwrap();
        }
        assert!(notes[1].body.contains(&format!("atm task get {review}")));
        // Restoring the exact linked review suppresses its obsolete invalidation.
        state
            .apply(
                base + 9,
                chrono::Utc::now(),
                &OrgEvent::TaskReviewStarted(atm_org::TaskReviewStarted {
                    task_id: id,
                    review_task: review,
                    by: Address::Owner,
                }),
            )
            .unwrap();
        assert!(notifications(&event, Some(&before), &state)
            .unwrap()
            .is_empty());
    }
    for review_state in [
        TaskState::Open,
        TaskState::Assigned,
        TaskState::Working,
        TaskState::Waiting,
        TaskState::Blocked,
        TaskState::ChangesRequested,
        TaskState::Submitted,
        TaskState::Accepted,
        TaskState::Cancelled,
        TaskState::Unknown,
    ] {
        for assigned in [false, true] {
            for related in [false, true] {
                let (mut state, id, review) =
                    invalidation_context(20, review_state, assigned, related);
                let before = state.task(&id).unwrap().clone();
                let event = OrgEvent::TaskVerdict(TaskVerdictGiven {
                    owes: vec![],
                    task_id: id.clone(),
                    verdict: TaskVerdict::Accepted,
                    review_task: None,
                    note: Some("é".repeat(8192)),
                    by: Address::Owner,
                });
                fold_composer_prefix(&mut state, 28, chrono::Utc::now(), &event);
                let messages = notifications(&event, Some(&before), &state).unwrap();
                let live = matches!(
                    review_state,
                    TaskState::Assigned
                        | TaskState::Working
                        | TaskState::Waiting
                        | TaskState::Blocked
                        | TaskState::ChangesRequested
                );
                assert_eq!(
                    messages.len(),
                    usize::from(live && assigned && related),
                    "review {review_state:?}, assigned={assigned}, related={related}"
                );
                if let Some(note) = messages.first() {
                    assert_eq!(note.task.as_ref(), Some(&review));
                    assert_eq!(note.kind, MessageKind::Note);
                }
                // A still-current linked R must never be called superseded.
                let mut current = state.clone();
                current
                    .apply(
                        29,
                        chrono::Utc::now(),
                        &OrgEvent::TaskReviewStarted(atm_org::TaskReviewStarted {
                            task_id: id.clone(),
                            review_task: review.clone(),
                            by: Address::Owner,
                        }),
                    )
                    .unwrap();
                assert!(notifications(&event, Some(&before), &current)
                    .unwrap()
                    .is_empty());
                // An unlinked child that judges T is not discovered by a scan.
                let mut unlinked = before.clone();
                unlinked.review_task = None;
                unlinked.state = TaskState::Submitted;
                assert!(notifications(&event, Some(&unlinked), &state)
                    .unwrap()
                    .is_empty());
            }
        }
    }
    let mut state = verdict_snapshot(TaskState::Working, true);
    state
        .apply(
            6,
            chrono::Utc::now(),
            &OrgEvent::AgentAdopted {
                agent_id: "p/next".parse().unwrap(),
                pane: "%2".into(),
                session_id: None,
            },
        )
        .unwrap();
    let before = state.task(&"t3".parse().unwrap()).unwrap().clone();
    let event = OrgEvent::TaskAssigned(atm_org::TaskAssigned {
        owes: vec![],
        task_id: before.id.clone(),
        agent_id: "p/next".parse().unwrap(),
        by: Address::Owner,
    });
    fold_composer_prefix(&mut state, 7, chrono::Utc::now(), &event);
    fold_composer_prefix(
        &mut state,
        8,
        chrono::Utc::now(),
        &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            owes: vec![],
            task_id: before.id.clone(),
            agent_id: "p/worker".parse().unwrap(),
            by: Address::Owner,
        }),
    );
    assert!(notifications(&event, Some(&before), &state)
        .unwrap()
        .iter()
        .all(|m| m.kind != MessageKind::Note));
    let mut state = verdict_snapshot(TaskState::Submitted, true);
    let before = state.task(&"t3".parse().unwrap()).unwrap().clone();
    let withdrawal = OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
        owes: vec![],
        task_id: before.id.clone(),
        state: TaskState::Working,
        reason: None,
        by: "p/worker".parse().unwrap(),
    });
    fold_composer_prefix(&mut state, 6, chrono::Utc::now(), &withdrawal);
    assert_eq!(
        notifications(&withdrawal, Some(&before), &state)
            .unwrap()
            .len(),
        1,
        "missing withdrawal notice"
    );
    let working = state.task(&before.id).unwrap().clone();
    assert!(notifications(&withdrawal, Some(&working), &state)
        .unwrap()
        .is_empty());
    fold_composer_prefix(
        &mut state,
        7,
        chrono::Utc::now(),
        &OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
            owes: vec![],
            task_id: before.id.clone(),
            what: TaskSubmission::Result,
            files: vec![],
            by: "p/worker".parse().unwrap(),
        }),
    );
    assert!(notifications(&withdrawal, Some(&before), &state)
        .unwrap()
        .is_empty());
}

// Break caught: missing committed context guesses a recipient or silently reports no notification.
#[tokio::test]
async fn missing_invalidation_context_is_explicitly_unconfirmed() {
    use crate::{
        eventlog::Envelope,
        org::{Request, TaskCommit},
    };
    use tokio::sync::{broadcast, watch};
    for missing_before in [false, true] {
        let (requests, mut receive) = mpsc::channel(8);
        let (_health, health) = watch::channel(Ok(5));
        let (committed, _) = broadcast::channel(8);
        let org = OrgHandle {
            requests,
            health,
            committed,
            reads: None,
        };
        let (before_state, _, _) = invalidation_context(20, TaskState::Working, true, true);
        let before = before_state.task(&"t20".parse().unwrap()).cloned();
        let call = tokio::spawn(execute_mutation(
            org,
            owner_caller(),
            |by| TaskCommand::SetState {
                task_id: "t20".parse().unwrap(),
                state: TaskState::Cancelled,
                reason: None,
                by,
            },
            |_| async { panic!("must not guess a notification audience") },
        ));
        let Request::Snapshot(reply) = receive.recv().await.unwrap() else {
            panic!("identity snapshot")
        };
        reply.send(before_state.clone()).unwrap();
        let Request::Execute { reply, now, .. } = receive.recv().await.unwrap() else {
            panic!("mutation")
        };
        let event = OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
            owes: vec![],
            task_id: "t20".parse().unwrap(),
            state: TaskState::Cancelled,
            reason: None,
            by: Address::Owner,
        });
        reply
            .send(Ok(TaskCommit {
                before: if missing_before { None } else { before },
                events: vec![Envelope {
                    seq: 28,
                    ts: now,
                    kind: event.kind().into(),
                    body: event.to_body(),
                }],
            }))
            .unwrap();
        let Request::Snapshot(reply) = receive.recv().await.unwrap() else {
            panic!("post-commit snapshot")
        };
        let mut current = if missing_before {
            before_state
        } else {
            // Preserve T but omit the linked R from the supplied snapshot.
            let mut current = verdict_snapshot(TaskState::Working, true);
            current
                .apply(20, now, &OrgEvent::TaskCreated(created("Work".into())))
                .unwrap();
            current
        };
        current.apply(28, now, &event).unwrap();
        reply.send(current).unwrap();
        let result = serde_json::to_value(call.await.unwrap().unwrap()).unwrap();
        assert_eq!(result["changed"], true);
        assert_eq!(
            result["notification"]["status"], "unconfirmed",
            "missing context must be explicit"
        );
        assert_eq!(
            result["notification"]["error"]["code"],
            if missing_before {
                "internal"
            } else {
                "not_found"
            }
        );
    }
}

// Break caught: answer copies an oversized note/stale files, loses review access, or guesses an assignee.
#[test]
fn verdict_answer_reads_note_and_review_by_reference() {
    for (choice, state_kind, word) in [
        (TaskVerdict::Accepted, TaskState::Working, "accepted"),
        (
            TaskVerdict::ChangesRequested,
            TaskState::ChangesRequested,
            "changes_requested",
        ),
    ] {
        for reviewed in [false, true] {
            for note in [None, Some("Checked é🙂".into()), Some("é".repeat(8192))] {
                let mut state = verdict_snapshot(state_kind, true);
                let now = chrono::Utc::now();
                let mut review = created("Review".into());
                review.kind = TaskKind::Review;
                review.judges = Some("t3".parse().unwrap());
                state.apply(6, now, &OrgEvent::TaskCreated(review)).unwrap();
                for seq in 7..87 {
                    state
                        .apply(
                            seq,
                            now,
                            &OrgEvent::TaskAttached(atm_org::TaskAttached {
                                task_id: if seq < 47 { "t3" } else { "t6" }.parse().unwrap(),
                                by: Address::Owner,
                                file: atm_org::TaskFile {
                                    path: format!("evidence-{seq}.md"),
                                    kind: TaskFileKind::Report,
                                    note: None,
                                },
                            }),
                        )
                        .unwrap();
                }
                let mut fact = verdict_fact(choice);
                fact.note = note;
                fact.review_task = reviewed.then(|| "t6".parse().unwrap());
                let id = fact.task_id.clone();
                let event = OrgEvent::TaskVerdict(fact);
                compare_composer_prefix(&state, &id, 87, now, &event);
                let answer = notification(&event, &state)
                    .unwrap()
                    .expect("missing verdict answer");
                let mut body = format!("Task t3 verdict recorded: {word}.\nRe-read the current task and verdict note before acting: atm task get t3\nResume only as its current state and approved brief allow.");
                if reviewed {
                    body.push_str("\nReview evidence: atm task get t6");
                }
                assert_eq!(
                    answer,
                    MessageContent {
                        delivery_notice: None,
                        from: Address::Owner,
                        to: "p/worker".parse().unwrap(),
                        kind: MessageKind::Answer,
                        body,
                        attachments: vec![],
                        task: Some("t3".parse().unwrap()),
                        post: None,
                    }
                );
                validate_send(&SendParams {
                    to: answer.to,
                    kind: answer.kind,
                    body: answer.body,
                    attachments: answer.attachments,
                    task: answer.task,
                })
                .unwrap();
            }
        }
        assert!(matches!(
            notification(
                &OrgEvent::TaskVerdict(verdict_fact(choice)),
                &verdict_snapshot(state_kind, false)
            ),
            Err(TaskError::Internal(_))
        ));
    }
    for state in [
        TaskState::Open,
        TaskState::Assigned,
        TaskState::Waiting,
        TaskState::Blocked,
        TaskState::Submitted,
        TaskState::InReview,
        TaskState::Accepted,
        TaskState::Cancelled,
        TaskState::Unknown,
    ] {
        for choice in [
            TaskVerdict::Accepted,
            TaskVerdict::ChangesRequested,
            TaskVerdict::Unknown,
        ] {
            assert!(notification(
                &OrgEvent::TaskVerdict(verdict_fact(choice)),
                &verdict_snapshot(state, true)
            )
            .unwrap()
            .is_none());
        }
    }
    for (choice, state) in [
        (TaskVerdict::Accepted, TaskState::ChangesRequested),
        (TaskVerdict::ChangesRequested, TaskState::Working),
        (TaskVerdict::Unknown, TaskState::Working),
    ] {
        assert!(notification(
            &OrgEvent::TaskVerdict(verdict_fact(choice)),
            &verdict_snapshot(state, true)
        )
        .unwrap()
        .is_none());
    }
}

// Break caught: composition uses the pre-command snapshot, or reports None as an enqueue error.
#[tokio::test]
async fn superseded_verdict_snapshot_does_not_emit_stale_wake() {
    use crate::{eventlog::Envelope, org::Request};
    use tokio::sync::{broadcast, watch};
    for choice in [TaskVerdict::Accepted, TaskVerdict::ChangesRequested] {
        let eligible = if choice == TaskVerdict::Accepted {
            TaskState::Working
        } else {
            TaskState::ChangesRequested
        };
        for state_kind in [
            eligible,
            TaskState::Submitted,
            TaskState::InReview,
            TaskState::Waiting,
            TaskState::Blocked,
            TaskState::Assigned,
            TaskState::Open,
            TaskState::Cancelled,
            TaskState::Accepted,
            TaskState::Unknown,
        ] {
            let (requests, mut receive) = mpsc::channel(8);
            let (_health, health) = watch::channel(Ok(5));
            let (committed, _) = broadcast::channel(8);
            let org = OrgHandle {
                requests,
                health,
                committed,
                reads: None,
            };
            let mut call = tokio::spawn(execute_mutation(
                org,
                owner_caller(),
                move |by| verdict(by, choice),
                |content| async move {
                    assert_eq!(content.to.to_string(), "p/worker");
                    Ok(MessageId::new(99))
                },
            ));
            let Request::Snapshot(reply) = receive.recv().await.unwrap() else {
                panic!("expected identity snapshot")
            };
            reply
                .send(verdict_snapshot(TaskState::Submitted, true))
                .unwrap();
            let Request::Execute { reply, now, .. } = receive.recv().await.unwrap() else {
                panic!("expected verdict")
            };
            let event = OrgEvent::TaskVerdict(verdict_fact(choice));
            reply
                .send(Ok(crate::org::TaskCommit {
                    before: verdict_snapshot(TaskState::Submitted, true)
                        .task(&"t3".parse().unwrap())
                        .cloned(),
                    events: vec![Envelope {
                        seq: 6,
                        ts: now,
                        kind: event.kind().into(),
                        body: event.to_body(),
                    }],
                }))
                .unwrap();
            let request = tokio::select! {
                request = receive.recv() => request,
                result = &mut call => panic!("missing verdict answer composition: {:?}", result.unwrap().unwrap()),
            };
            let Some(Request::Snapshot(reply)) = request else {
                panic!("missing verdict answer composition: no fresh post-verdict snapshot")
            };
            // A reassignment is represented by Assigned, not the old Working snapshot.
            reply.send(verdict_snapshot(state_kind, true)).unwrap();
            let result = serde_json::to_value(call.await.unwrap().unwrap()).unwrap();
            assert_eq!(result["changed"], true);
            if state_kind == eligible {
                assert_eq!(
                    result["notification"],
                    serde_json::json!({"status":"queued","message_id":"m99"})
                );
            } else {
                assert_eq!(result["notification"], serde_json::Value::Null);
            }
        }
    }
}

// Break caught: enqueue failure hides/undoes a committed verdict or calls its answer a report.
#[tokio::test]
async fn verdict_enqueue_failure_preserves_committed_state() {
    for (choice, wanted) in [
        (TaskVerdict::Accepted, TaskState::Working),
        (TaskVerdict::ChangesRequested, TaskState::ChangesRequested),
    ] {
        let (_dir, org, cancel) = verdict_org().await;
        let result = execute_mutation(
            org.clone(),
            owner_caller(),
            move |by| verdict(by, choice),
            |_| async {
                Err(TaskError::Organisation(OrgServiceError::Unavailable(
                    "unknown append outcome".into(),
                )))
            },
        )
        .await
        .unwrap();
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(result["changed"], true);
        assert_eq!(
            result["notification"]["status"], "unconfirmed",
            "missing verdict answer enqueue"
        );
        assert_eq!(result["notification"]["error"]["code"], "unavailable");
        assert!(result["notification"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("task t3 committed; automatic answer enqueue was not confirmed"));
        let state = org.snapshot().await.unwrap();
        assert_eq!(state.task(&"t3".parse().unwrap()).unwrap().state, wanted);
        assert_eq!(state.messages().count(), 0);
        cancel.cancel();
    }
}

// Break caught: a creator Note failure hides the committed verdict, labels it an answer,
// or retries the write on a terminal task.
#[tokio::test]
async fn carry_back_note_enqueue_is_not_the_commit() {
    // The real organisation actor loads the frozen prefix from a private journal.
    use crate::eventlog::{EventLog, Stream};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let log = EventLog::open(&path, Stream::Events).unwrap();
    let mut state = OrgState::default();
    let mut stats = atm_org::ReplayStats::default();
    for line in include_str!("../../../atm-org/tests/fixtures/task_carry_back_rollback.jsonl")
        .lines()
        .take(19)
    {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        let ts = row["ts"].as_str().unwrap().parse().unwrap();
        let kind = row["kind"].as_str().unwrap();
        let seq = log.append(ts, kind, row["body"].clone()).await.unwrap();
        stats
            .apply_parts(&mut state, seq, ts, kind, &row["body"])
            .unwrap();
    }
    // Use the real actor and appender directly to avoid reopening a still-held log lock.
    use tokio::sync::{broadcast, watch};
    let (requests, receive) = mpsc::channel(8);
    let (writer_health, health) = watch::channel(Ok(stats.applied));
    let (publish, _) = broadcast::channel(8);
    let org = OrgHandle {
        requests,
        health,
        committed: publish.clone(),
        reads: None,
    };
    let cancel = CancellationToken::new();
    let actor = tokio::spawn(crate::org::actor::run(
        state,
        receive,
        writer_health,
        publish,
        cancel.clone(),
        move |row| {
            let log = log.clone();
            async move { log.append(row.ts, &row.kind, row.body).await }
        },
    ));
    let make = |by| TaskCommand::CarryBack {
        task_id: "t7".parse().unwrap(),
        fix_task: "t12".parse().unwrap(),
        review_task: "t15".parse().unwrap(),
        note: "Covers the missing case.".into(),
        by,
    };
    let result = execute_mutation(org.clone(), owner_caller(), make, |content| async move {
        assert_eq!(content.kind, MessageKind::Note);
        assert_eq!(content.to.to_string(), "p/creator");
        Err(TaskError::Organisation(OrgServiceError::Unavailable(
            "fixture append failed".into(),
        )))
    })
    .await
    .unwrap();
    let Some(Notification::Unconfirmed { error }) = result.notification else {
        panic!("missing enqueue diagnostic");
    };
    assert!(result.changed);
    assert!(error
        .message
        .contains("task t7 committed; automatic note enqueue was not confirmed"));
    let state = org.snapshot().await.unwrap();
    assert_eq!(
        state.task(&"t7".parse().unwrap()).unwrap().state,
        TaskState::Accepted
    );
    assert_eq!(state.messages().count(), 0);
    let end = org.status().unwrap();
    assert!(
        execute_mutation(org.clone(), owner_caller(), make, |_| async {
            panic!("unexpected second send")
        })
        .await
        .is_err()
    );
    assert_eq!(org.status().unwrap(), end);
    cancel.cancel();
    actor.await.unwrap();
}

// Break caught: a changed task gets a stale note, or System creator mail is unroutable.
#[test]
fn carry_back_note_tracks_the_committed_close_without_waking_the_holder() {
    let original = "t3".parse().unwrap();
    let fix = "t6".parse().unwrap();
    let review = "t9".parse().unwrap();
    let state = verdict_snapshot(TaskState::Accepted, true);
    let mut task = state.task(&original).unwrap().clone();
    task.creator = Address::System;
    let at = task.changed_at;
    let mut fact = verdict_fact(TaskVerdict::Accepted);
    fact.by = "p/lead".parse().unwrap();
    fact.note = Some("Accepted via fix t6 (review t9); reason".into());
    task.reason.clone_from(&fact.note);
    let note = carry_back_notice(&fact, &fix, &review, &task, at).unwrap();
    assert_eq!(note.to, Address::Owner);
    assert_eq!(note.from, fact.by);
    assert_eq!(note.kind, MessageKind::Note);
    assert_eq!(note.task, Some(original));
    assert!(note.attachments.is_empty());
    task.state = TaskState::Open;
    assert!(carry_back_notice(&fact, &fix, &review, &task, at).is_none());
    task.state = TaskState::Accepted;
    task.reason = Some("New verdict".into());
    assert!(carry_back_notice(&fact, &fix, &review, &task, at).is_none());
    task.reason.clone_from(&fact.note);
    task.changed_at += chrono::TimeDelta::seconds(1);
    assert!(carry_back_notice(&fact, &fix, &review, &task, at).is_none());
}

// Break caught: dropping/timing out a verdict waiter drops its retained enqueue or permit.
#[tokio::test]
async fn verdict_worker_retains_enqueue_after_waiter_loss() {
    for choice in [TaskVerdict::Accepted, TaskVerdict::ChangesRequested] {
        for timeout in [false, true] {
            let (_dir, org, cancel) = verdict_org().await;
            let tasks = TaskHandle::new(org.clone());
            let workers = tasks.workers.clone();
            let (entered, entry) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            let (done, finished) = oneshot::channel();
            let sender = org.clone();
            let mut gate = Some((entered, gate, done));
            let call = tokio::spawn(async move {
                tasks
                    .run(execute_mutation_keyed(
                        tasks.org.clone(),
                        owner_caller(),
                        move |by| verdict(by, choice),
                        move |content, key| {
                            let (entered, gate, done) = gate.take().unwrap();
                            let sender = sender.clone();
                            async move {
                                entered.send(()).unwrap();
                                gate.await.unwrap();
                                let result = enqueue(sender, content, key).await;
                                done.send(()).unwrap();
                                result
                            }
                        },
                    ))
                    .await
            });
            entry.await.expect("missing verdict answer enqueue");
            if timeout {
                // Only an in-memory enqueue gate is pending; real log I/O is complete.
                tokio::time::pause();
                assert!(matches!(call.await.unwrap(), Err(TaskError::Timeout)));
                tokio::time::resume();
            } else {
                call.abort();
                assert!(call.await.unwrap_err().is_cancelled());
            }
            assert!(workers.clone().try_acquire_many_owned(64).is_err());
            release.send(()).unwrap();
            finished.await.unwrap();
            drop(workers.acquire_many_owned(64).await.unwrap());
            let state = org.snapshot().await.unwrap();
            assert_eq!(
                state.task(&"t3".parse().unwrap()).unwrap().state,
                if choice == TaskVerdict::Accepted {
                    TaskState::Working
                } else {
                    TaskState::ChangesRequested
                }
            );
            let messages: Vec<_> = state.messages().collect();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].content.kind, MessageKind::Answer);
            assert_eq!(messages[0].content.task.as_ref().unwrap().to_string(), "t3");
            cancel.cancel();
        }
    }
}

// Break caught: replay fabricates a lost verdict wake or duplicates an already committed answer.
#[tokio::test]
async fn verdict_prefix_and_answer_replay_do_not_fabricate_messages() {
    for complete in [false, true] {
        let (dir, org, cancel) = verdict_org().await;
        if complete {
            let sender = org.clone();
            let result = execute_mutation_keyed(
                org.clone(),
                owner_caller(),
                |by| verdict(by, TaskVerdict::Accepted),
                move |content, key| enqueue(sender.clone(), content, key),
            )
            .await
            .unwrap();
            assert!(
                matches!(result.notification, Some(Notification::Queued { .. })),
                "missing verdict answer"
            );
        } else {
            let (entered, entry) = oneshot::channel();
            let mut entered = Some(entered);
            let call = tokio::spawn(execute_mutation(
                org.clone(),
                owner_caller(),
                |by| verdict(by, TaskVerdict::Accepted),
                move |_| {
                    let entered = entered.take().unwrap();
                    async move {
                        entered.send(()).unwrap();
                        std::future::pending::<Result<MessageId, TaskError>>().await
                    }
                },
            ));
            entry.await.expect("missing verdict answer enqueue");
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
        }
        let before = org.snapshot().await.unwrap();
        assert_eq!(
            before.task(&"t3".parse().unwrap()).unwrap().state,
            TaskState::Working
        );
        assert_eq!(before.messages().count(), usize::from(complete));
        let next = tempfile::tempdir().unwrap();
        copy(dir.path(), next.path());
        compare_composer_history(durable::disk_facts(next.path(), 0));
        cancel.cancel();
        let stop = CancellationToken::new();
        let reopened = OrgHandle::open(next.path().into(), stop.clone()).await;
        assert_eq!(reopened.snapshot().await.unwrap(), before);
        stop.cancel();
    }
}

// Break caught: an internally created task addresses its report to system, which has no inbox.
#[test]
fn system_created_task_report_falls_back_to_owner() {
    let mut state = OrgState::default();
    let mut task = created("Work".into());
    task.creator = Address::System;
    state
        .apply(1, chrono::Utc::now(), &OrgEvent::TaskCreated(task))
        .unwrap();
    let event = OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
        owes: vec![],
        task_id: "t1".parse().unwrap(),
        what: TaskSubmission::Result,
        files: vec![],
        by: "p/worker".parse().unwrap(),
    });
    let report = notification(&event, &state).unwrap().unwrap();
    assert_eq!(report.to, Address::Owner);
    assert!(report
        .body
        .ends_with("\nCreator is system; report routed to owner."));
    let now = chrono::Utc::now();
    state
        .apply(
            2,
            now,
            &OrgEvent::ProjectRegistered {
                project_id: "p".parse().unwrap(),
                root: "/p".into(),
            },
        )
        .unwrap();
    state
        .apply(
            3,
            now,
            &OrgEvent::AgentAdopted {
                agent_id: "p/worker".parse().unwrap(),
                pane: "%1".into(),
                session_id: None,
            },
        )
        .unwrap();
    fold_composer_prefix(
        &mut state,
        4,
        now,
        &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            task_id: "t1".parse().unwrap(),
            agent_id: "p/worker".parse().unwrap(),
            by: Address::Owner,
            owes: vec![],
        }),
    );
    fold_composer_prefix(&mut state, 5, now, &event);
}

// Break caught: waiter cancellation drops a post-commit enqueue or releases its permit early.
#[tokio::test]
async fn cancelled_waiter_leaves_worker_to_finish_enqueue_exactly_once() {
    retained_worker(false).await;
}
// Break caught: the service timeout aborts admitted work or permits replacement workers.
#[tokio::test]
async fn timed_out_waiter_leaves_worker_to_finish_enqueue_exactly_once() {
    retained_worker(true).await;
}
async fn retained_worker(timeout: bool) {
    let (_dir, org, cancel) = org().await;
    let tasks = TaskHandle::new(org.clone());
    let workers = tasks.workers.clone();
    let (entered, entry) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let (done, finished) = oneshot::channel();
    let sender = org.clone();
    let mut gate = Some((entered, gate, done));
    let call = tokio::spawn(async move {
        tasks
            .run(execute_mutation_keyed(
                tasks.org.clone(),
                caller(),
                assign,
                move |content, key| {
                    let (entered, gate, done) = gate.take().unwrap();
                    let sender = sender.clone();
                    async move {
                        entered.send(()).unwrap();
                        gate.await.unwrap();
                        let result = enqueue(sender, content, key).await;
                        done.send(()).unwrap();
                        result
                    }
                },
            ))
            .await
    });
    entry.await.unwrap();
    if timeout {
        // All real log I/O has completed; only an in-memory gate is in flight.
        tokio::time::pause();
        assert!(matches!(call.await.unwrap(), Err(TaskError::Timeout)));
        tokio::time::resume();
    } else {
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
    }
    assert!(workers.clone().try_acquire_many_owned(64).is_err());
    release.send(()).unwrap();
    finished.await.unwrap();
    drop(workers.acquire_many_owned(64).await.unwrap());
    let state = org.snapshot().await.unwrap();
    assert_eq!(
        state.task(&"t3".parse().unwrap()).unwrap().state,
        TaskState::Assigned
    );
    let messages: Vec<_> = state.messages().collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content.task.as_ref().unwrap().to_string(), "t3");
    cancel.cancel();
}

// Break caught: admission parks more callers, or cancellation creates more than 64 workers.
#[tokio::test]
async fn full_pool_refuses_the_next_mutation_without_waiting_for_a_slot() {
    let tasks = TaskHandle::new(OrgHandle::disabled("not used by admission"));
    let release = CancellationToken::new();
    let (entered, mut entry) = mpsc::unbounded_channel();
    let mut calls = Vec::new();
    for _ in 0..64 {
        let tasks = tasks.clone();
        let gate = release.clone();
        let entered = entered.clone();
        calls.push(tokio::spawn(async move {
            tasks
                .run(async move {
                    entered.send(()).unwrap();
                    gate.cancelled().await;
                    Ok(())
                })
                .await
        }));
    }
    for _ in 0..64 {
        entry.recv().await.unwrap();
    }
    assert!(matches!(
        tasks.run(async { Ok(()) }).await,
        Err(TaskError::Unavailable(_))
    ));
    release.cancel();
    for call in calls {
        call.await.unwrap().unwrap();
    }
    tasks.run(async { Ok(()) }).await.unwrap();
}

// Break caught: enqueue failure hides the committed task or claims no effect/delivery.
#[tokio::test]
async fn enqueue_failure_is_a_partial_result_not_a_failed_transition() {
    let (_dir, org, cancel) = org().await;
    let result = execute_mutation(org.clone(), caller(), assign, |_| async {
        Err(TaskError::Organisation(OrgServiceError::Unavailable(
            "unknown append outcome".into(),
        )))
    })
    .await
    .unwrap();
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["task_id"], "t3");
    assert_eq!(result["changed"], true);
    assert_eq!(result["notification"]["status"], "unconfirmed");
    assert_eq!(result["notification"]["error"]["code"], "unavailable");
    assert!(result["notification"]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("task t3 committed"));
    let state = org.snapshot().await.unwrap();
    assert_eq!(
        state.task(&"t3".parse().unwrap()).unwrap().state,
        TaskState::Assigned
    );
    assert_eq!(state.messages().count(), 0);
    cancel.cancel();
}

#[derive(Clone, Copy)]
enum NoticeSeam {
    WakeTimeout,
    RepairWins,
    PostReceiptLost,
    PostNotWritten,
    OwnerSawPost,
    OwnerHealTimeout,
    VerdictActorBecomesAssignee,
    VerdictToLaterHolder,
}

// Use the real writer and fold. At the chosen seam, intercept only the reply
// or append under test; the worker cannot progress until this proxy replies.
async fn mutate_at_notice_seam(
    org: &OrgHandle,
    seam: NoticeSeam,
    caller: CallContext,
    make: impl FnOnce(TaskActor) -> TaskCommand + Send + 'static,
) -> MutationResult {
    use crate::org::{channel_post::repair, Request};
    use atm_org::{ChannelCommand, PostTarget};

    let (requests, mut receive) = mpsc::channel(8);
    let proxy = OrgHandle {
        requests,
        ..org.clone()
    };
    let real = org.clone();
    let forward = tokio::spawn(async move {
        while let Some(request) = receive.recv().await {
            let Request::Execute {
                command,
                now,
                caller_pane,
                stamp_notices,
                reply,
            } = request
            else {
                real.submit(request).unwrap();
                continue;
            };
            let wake = matches!(command.as_ref(), OrgCommand::SendMessage(m) if m.post.is_some());
            let heal = matches!(
                command.as_ref(),
                OrgCommand::Channel(ChannelCommand::Seen { .. })
            );
            let project_post = match command.as_ref() {
                OrgCommand::Channel(ChannelCommand::Post(request)) => match &request.target {
                    PostTarget::Channel(channel) => Some(channel.clone()),
                    _ => None,
                },
                _ => None,
            };
            let stale_verdict = match (seam, command.as_ref()) {
                (
                    NoticeSeam::VerdictActorBecomesAssignee | NoticeSeam::VerdictToLaterHolder,
                    OrgCommand::Task(TaskCommand::Verdict { task_id, by, .. }),
                ) => Some((task_id.clone(), by.clone())),
                _ => None,
            };
            let outcome = if (wake && matches!(seam, NoticeSeam::WakeTimeout))
                || (heal && matches!(seam, NoticeSeam::OwnerHealTimeout))
                || (project_post.is_some() && matches!(seam, NoticeSeam::PostNotWritten))
            {
                Err(OrgServiceError::Timeout)
            } else {
                let result = real
                    .execute_receipt(*command, now, caller_pane, stamp_notices)
                    .await;
                if let (Some((task_id, by)), Ok(commit)) = (stale_verdict, &result) {
                    assert_eq!(commit.events.first().unwrap().kind, "task.verdict");
                    let agent_id = match (seam, &by.who) {
                        (NoticeSeam::VerdictToLaterHolder, Address::Owner) => {
                            "p/lead".parse().unwrap()
                        }
                        (NoticeSeam::VerdictActorBecomesAssignee, Address::Agent(agent)) => {
                            agent.clone()
                        }
                        _ => panic!("unexpected verdict fixture actor"),
                    };
                    // The original verdict is now committed for the old worker;
                    // change the assignment before releasing that verdict receipt.
                    for command in [
                        TaskCommand::Assign {
                            task_id: task_id.clone(),
                            agent_id,
                            by: by.clone(),
                        },
                        TaskCommand::SetState {
                            task_id,
                            state: TaskState::Working,
                            reason: None,
                            by: if matches!(seam, NoticeSeam::VerdictToLaterHolder) {
                                TaskActor {
                                    who: "p/lead".parse().unwrap(),
                                    manager_of: None,
                                }
                            } else {
                                by
                            },
                        },
                    ] {
                        assert_eq!(
                            real.execute(OrgCommand::Task(command), now)
                                .await
                                .unwrap()
                                .len(),
                            1
                        );
                    }
                }
                if let (Some(channel), Ok(committed)) = (project_post, &result) {
                    let posted = committed.events.first().unwrap();
                    assert_eq!(posted.kind, "channel.posted");
                    match seam {
                        NoticeSeam::WakeTimeout
                        | NoticeSeam::VerdictActorBecomesAssignee
                        | NoticeSeam::VerdictToLaterHolder => (),
                        NoticeSeam::PostNotWritten => panic!("the refused post was forwarded"),
                        NoticeSeam::RepairWins => {
                            assert_eq!(repair(&real, now, false).await.unwrap(), 1)
                        }
                        NoticeSeam::PostReceiptLost => {
                            reply.send(Err(OrgServiceError::Timeout)).unwrap();
                            continue;
                        }
                        NoticeSeam::OwnerSawPost | NoticeSeam::OwnerHealTimeout => {
                            real.execute(
                                OrgCommand::Channel(ChannelCommand::Seen {
                                    channel,
                                    reader: Address::Owner,
                                    through: MessageId::new(posted.seq),
                                }),
                                now,
                            )
                            .await
                            .unwrap();
                        }
                    }
                }
                result
            };
            reply.send(outcome).unwrap();
        }
    });
    let result = TaskHandle::new(proxy).mutate(caller, make).await.unwrap();
    forward.await.unwrap();
    result
}

async fn listed_org() -> (tempfile::TempDir, OrgHandle, CancellationToken) {
    let rig = org().await;
    rig.1
        .execute(
            OrgCommand::Adopt {
                agent_id: "p/lead".parse().unwrap(),
                pane: "%2".into(),
                session_id: None,
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    rig
}

// Break caught: an unconfirmed wake hides a changed task or its durable post
// cannot be recovered. A lost post receipt must not trigger a second post.
#[tokio::test]
async fn task_wake_append_unconfirmed_but_committed_post_repairs_once() {
    use crate::org::channel_post::repair;
    for seam in [NoticeSeam::WakeTimeout, NoticeSeam::PostReceiptLost] {
        let (_dir, org, cancel) = listed_org().await;
        let cursor = org.status().unwrap();
        let result = mutate_at_notice_seam(&org, seam, owner_caller(), assign).await;
        assert!(result.changed);
        let Some(Notification::Unconfirmed { error }) = result.notification else {
            panic!("the post/wake receipt was not confirmed: {result:?}");
        };
        assert_eq!(error.code, "timeout");
        assert!(error
            .message
            .contains("inspect the task and inbox before resending"));
        let prefix = org
            .tail(crate::org::TailParams {
                after_seq: cursor,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            prefix.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["task.assigned", "channel.posted"]
        );
        let state = org.snapshot().await.unwrap();
        assert_eq!(
            state.task(&"t3".parse().unwrap()).unwrap().state,
            TaskState::Assigned
        );
        let missing = atm_org::channel_query::missing_wakes(&state);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].post, Some(MessageId::new(prefix[1].seq)));
        assert_eq!(state.messages().count(), 0);
        let now = chrono::Utc::now();
        assert_eq!(repair(&org, now, false).await.unwrap(), 1);
        assert_eq!(repair(&org, now, false).await.unwrap(), 0);
        let after = org.snapshot().await.unwrap();
        assert_eq!(after.messages().next().unwrap().content, missing[0]);
        let retry = TaskHandle::new(org.clone())
            .mutate(owner_caller(), assign)
            .await
            .unwrap();
        assert!(!retry.changed && retry.notification.is_none());
        assert_eq!(org.snapshot().await.unwrap(), after);
        cancel.cancel();
    }
}

// Break caught: a repair that writes first turns a confirmed enqueue into
// Unconfirmed, returns the post ID, or causes a duplicate notification.
#[tokio::test]
async fn task_enqueue_confirms_a_wake_the_repair_already_wrote() {
    let (_dir, org, cancel) = listed_org().await;
    let result = mutate_at_notice_seam(&org, NoticeSeam::RepairWins, owner_caller(), assign).await;
    let Some(Notification::Queued { message_id }) = result.notification else {
        panic!("repair should confirm the wake: {result:?}");
    };
    let state = org.snapshot().await.unwrap();
    assert_eq!(state.messages().count(), 1);
    let row = state.message(&message_id).unwrap();
    let post = row
        .content
        .post
        .expect("repair must have written a linked row");
    assert!(post < message_id);
    assert_eq!(
        atm_org::channel_query::wake_for(&state, post, &row.content.to),
        Some(message_id)
    );
    cancel.cancel();
}

// Break caught: the owner's marker is ignored, or a heal failure is reported
// as an unconfirmed enqueue even though the row is already durable.
#[tokio::test]
async fn task_owner_wake_respects_seen_marker_without_downgrading_its_receipt() {
    for seam in [NoticeSeam::OwnerSawPost, NoticeSeam::OwnerHealTimeout] {
        let (_dir, org, cancel) = listed_org().await;
        org.execute(
            OrgCommand::Task(assign(TaskActor {
                who: Address::Owner,
                manager_of: None,
            })),
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let result = mutate_at_notice_seam(&org, seam, caller(), |by| TaskCommand::Submit {
            task_id: "t3".parse().unwrap(),
            what: TaskSubmission::Result,
            files: vec![],
            by,
        })
        .await;
        let Some(Notification::Queued { message_id }) = result.notification else {
            panic!("the owner wake was durable: {result:?}");
        };
        let state = org.snapshot().await.unwrap();
        let row = state.message(&message_id).unwrap();
        assert_eq!(row.content.to, Address::Owner);
        assert!(row.content.post.is_some());
        assert_eq!(
            row.read_at.is_some(),
            matches!(seam, NoticeSeam::OwnerSawPost)
        );
        cancel.cancel();
    }
}

// Break caught: a late snapshot fabricates a self-answer after a different
// seat's plan was approved and the verdict giver became the new holder.
#[tokio::test]
async fn stale_verdict_to_actor_is_suppressed_before_posting() {
    let (_dir, org, cancel) = listed_org().await;
    let lead: AgentId = "p/lead".parse().unwrap();
    let worker: AgentId = "p/worker".parse().unwrap();
    let now = chrono::Utc::now();
    let creator = TaskActor {
        who: Address::Agent(lead.clone()),
        manager_of: None,
    };
    let created = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(TaskCreated {
                creator: creator.who.clone(),
                ..created("Review plan".into())
            })),
            now,
        )
        .await
        .unwrap();
    let id: TaskId = format!("t{}", created[0].seq).parse().unwrap();
    for command in [
        TaskCommand::Assign {
            task_id: id.clone(),
            agent_id: worker.clone(),
            by: creator,
        },
        TaskCommand::Submit {
            task_id: id.clone(),
            what: TaskSubmission::Plan,
            files: vec![],
            by: TaskActor {
                who: Address::Agent(worker),
                manager_of: None,
            },
        },
    ] {
        org.execute(OrgCommand::Task(command), now).await.unwrap();
    }
    let cursor = org.status().unwrap();
    let judged = id.clone();
    let result = mutate_at_notice_seam(
        &org,
        NoticeSeam::VerdictActorBecomesAssignee,
        CallContext {
            from_pane: Some(CallerPane("%2".into())),
            ..caller()
        },
        move |by| TaskCommand::Verdict {
            task_id: judged,
            verdict: TaskVerdict::Accepted,
            review_task: None,
            note: None,
            by,
        },
    )
    .await;
    let state = org.snapshot().await.unwrap();
    let task = state.task(&id).unwrap();
    assert_eq!(task.agent_id, Some(lead));
    assert_eq!(task.state, TaskState::Working);
    assert!(result.changed);
    assert!(
        result.notification.is_none(),
        "a stale verdict is now addressed to its actor: {result:?}"
    );
    let events = org
        .tail(crate::org::TailParams {
            after_seq: cursor,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        ["task.verdict", "task.assigned", "task.state_changed"]
    );
    assert_eq!(state.messages().count(), 0);
    cancel.cancel();
}

// Break caught: restart synthesizes messages for a task-only durable prefix, contrary to the approved limit.
#[tokio::test]
async fn task_only_durable_prefix_replays_without_fabricating_a_message() {
    let (dir, org, cancel) = org().await;
    let (entered, entry) = oneshot::channel();
    let mut entered = Some(entered);
    let task = tokio::spawn(execute_mutation(org.clone(), caller(), assign, move |_| {
        let entered = entered.take().unwrap();
        async move {
            entered.send(()).unwrap();
            std::future::pending::<Result<MessageId, TaskError>>().await
        }
    }));
    entry.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    // Copy the real committed log while no append is in flight, giving the
    // next lifetime its own stream lock, as message persistence tests do.
    let next = tempfile::tempdir().unwrap();
    copy(dir.path(), next.path());
    compare_composer_history(durable::disk_facts(next.path(), 0));
    cancel.cancel();
    let stop = CancellationToken::new();
    let reopened = OrgHandle::open(next.path().into(), stop.clone()).await;
    let state = reopened.snapshot().await.unwrap();
    assert_eq!(
        state.task(&"t3".parse().unwrap()).unwrap().state,
        TaskState::Assigned
    );
    assert_eq!(state.messages().count(), 0);
    stop.cancel();
}
// Break caught: one missing brief stays missing after a successful first runtime startup pass.
#[tokio::test]
async fn stopped_before_brief_post_recovers_one_brief_at_start() {
    stopped_prefix(None).await;
    stopped_prefix(Some(14_000_000)).await;
}

async fn stopped_prefix(base: Option<u64>) {
    use crate::org::{
        channel_post::spawn_wake_repair,
        messages::MessageClock,
        task_notice_recovery::{self, Pass},
        TailParams,
    };
    use atm_org::Mention;
    use tokio::time::{timeout, Instant};

    async fn assert_task_only_prefix(org: &OrgHandle, task: &TaskId, stage: &str) -> u64 {
        let state = org.snapshot().await.unwrap();
        let task = state.task(task).unwrap();
        assert_eq!(task.state, TaskState::Assigned, "{stage}");
        assert_eq!(task.agent_id, Some("p/worker".parse().unwrap()), "{stage}");
        assert!(task.files.is_empty(), "{stage}");
        assert_eq!(state.messages().count(), 0, "{stage} wake rows");
        let log = org.tail(TailParams::default()).await.unwrap();
        assert_eq!(
            log.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            [
                "project.registered",
                "agent.adopted",
                "task.created",
                "task.assigned"
            ],
            "{stage} exact committed journal prefix"
        );
        let assigned = log.last().unwrap().seq;
        eprintln!("{stage}: task.assigned={assigned}; channel.posted=0; msg.sent=0");
        assigned
    }

    let (dir, org, cancel, task) = org_with_origin(base).await;
    let (entered, entry) = oneshot::channel();
    let mut entered = Some(entered);
    let assigned_task = task.clone();
    let worker = tokio::spawn(execute_mutation(
        org.clone(),
        owner_caller(),
        move |by| TaskCommand::Assign {
            task_id: assigned_task,
            agent_id: "p/worker".parse().unwrap(),
            by,
        },
        move |content| {
            let entered = entered.take().unwrap();
            async move {
                entered.send(content).unwrap();
                std::future::pending::<Result<MessageId, TaskError>>().await
            }
        },
    ));
    let intended = timeout(Duration::from_secs(15), entry)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(intended.task.as_ref(), Some(&task));
    assert_eq!(intended.kind, MessageKind::Brief);
    assert_eq!(intended.to, Address::Agent("p/worker".parse().unwrap()));
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    let assigned = assert_task_only_prefix(&org, &task, "before restart").await;
    if let Some(base) = base {
        assert!(assigned > base);
    }
    let next = tempfile::tempdir().unwrap();
    copy(dir.path(), next.path());
    cancel.cancel();

    let stop = CancellationToken::new();
    let reopened = OrgHandle::open(next.path().into(), stop.clone()).await;
    assert_eq!(
        assert_task_only_prefix(&reopened, &task, "plain replay").await,
        assigned
    );
    let repair_cancel = stop.child_token();
    let (mut status, repair) = spawn_wake_repair(
        reopened.clone(),
        MessageClock::new(Instant::now(), chrono::Utc::now()),
        repair_cancel.clone(),
    );
    let notice_pass =
        task_notice_recovery::run(reopened.clone(), Instant::now(), stop.child_token()).await;
    assert_eq!(notice_pass, Pass::Finished);
    let covered = timeout(Duration::from_secs(15), status.wait_for(|s| s.is_ok()))
        .await
        .expect("first runtime wake-repair pass must finish, not time out")
        .expect("health receiver closed")
        .as_ref()
        .copied()
        .unwrap();
    assert!(covered >= assigned);
    eprintln!("startup wake repair: successful pass through {covered}");
    let log = reopened.tail(TailParams::default()).await.unwrap();
    let state = reopened.snapshot().await.unwrap();
    repair_cancel.cancel();
    timeout(Duration::from_secs(15), repair)
        .await
        .unwrap()
        .unwrap();
    stop.cancel();

    let worker: AgentId = "p/worker".parse().unwrap();
    let briefs: Vec<_> = log
        .iter()
        .filter_map(|e| match OrgEvent::from_parts(&e.kind, &e.body).unwrap() {
            Some(OrgEvent::ChannelPosted(p))
                if p.task.as_ref() == Some(&task)
                    && p.kind == MessageKind::Brief
                    && p.mentions == [Mention::Seat(worker.clone())] =>
            {
                Some(e.seq)
            }
            _ => None,
        })
        .collect();
    eprintln!(
        "after successful startup: matching brief posts={}; wake rows={}",
        briefs.len(),
        state.messages().count()
    );
    assert_eq!(
        briefs.len(),
        1,
        "durable brief-post count after successful startup ({task}, brief, p/worker)"
    );
    let brief_id: MessageId = format!("m{}", briefs[0]).parse().unwrap();
    let rows: Vec<_> = state.messages().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content.post, Some(brief_id));
    assert_eq!(rows[0].content.kind, MessageKind::Brief);
    assert_eq!(rows[0].content.task, intended.task);
    assert_eq!(rows[0].content.to, intended.to);
    let key = NoticeKey {
        fact: assigned,
        slot: 0,
    };
    let paid = state.notice_post(key).unwrap();
    assert_eq!(paid.id, brief_id);
    assert_eq!(paid.content.notice, Some(key));
    assert_eq!(state.owed_notices(None, None).count(), 0);
    let tail = log.last().unwrap().seq;
    assert_eq!(tail - assigned, 2);
    let again = tempfile::tempdir().unwrap();
    copy(next.path(), again.path());
    let final_stop = CancellationToken::new();
    let again = OrgHandle::open(again.path().into(), final_stop.clone()).await;
    assert_eq!(
        task_notice_recovery::run(again.clone(), Instant::now(), final_stop.child_token()).await,
        Pass::Finished
    );
    let (mut repaired, handle) = spawn_wake_repair(
        again.clone(),
        MessageClock::new(Instant::now(), chrono::Utc::now()),
        final_stop.child_token(),
    );
    assert_eq!(
        timeout(Duration::from_secs(15), repaired.wait_for(|s| s.is_ok()))
            .await
            .unwrap()
            .unwrap()
            .as_ref()
            .copied(),
        Ok(tail)
    );
    assert_eq!(again.status().unwrap(), tail);
    assert_eq!(
        again
            .tail(TailParams {
                after_seq: tail,
                ..TailParams::default()
            })
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(again.snapshot().await.unwrap(), state);
    final_stop.cancel();
    timeout(Duration::from_secs(15), handle)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn boot_refusal_does_not_block_later_notice_and_only_uses_frozen_files() {
    use crate::org::task_notice_recovery::{self, Pass};
    let (dir, org, cancel) = org().await;
    let first: TaskId = "t3".parse().unwrap();
    let owner = || TaskActor {
        who: Address::Owner,
        manager_of: None,
    };
    let now = chrono::Utc::now();
    for n in 0..33 {
        org.execute(
            OrgCommand::Task(TaskCommand::Attach {
                task_id: first.clone(),
                file: atm_org::TaskFile {
                    path: format!("/brief-{n}.md"),
                    kind: TaskFileKind::Brief,
                    note: None,
                },
                by: owner(),
            }),
            now,
        )
        .await
        .unwrap();
    }
    TaskHandle::new(org.clone())
        .mutate(owner_caller(), assign)
        .await
        .unwrap();
    let refused_key = NoticeKey {
        fact: org.status().unwrap(),
        slot: 0,
    };
    let mut input = created("Another task".into());
    input.files.push(atm_org::TaskFile {
        path: "/before.md".into(),
        kind: TaskFileKind::Brief,
        note: None,
    });
    let created = org
        .execute(OrgCommand::Task(TaskCommand::Create(input)), now)
        .await
        .unwrap();
    let later: TaskId = format!("t{}", created[0].seq).parse().unwrap();
    let new_task = later.clone();
    execute_mutation(
        org.clone(),
        owner_caller(),
        move |by| TaskCommand::Assign {
            task_id: new_task,
            agent_id: "p/worker".parse().unwrap(),
            by,
        },
        |_content| async { Err(TaskError::Timeout) },
    )
    .await
    .unwrap();
    let later_key = NoticeKey {
        fact: org.status().unwrap(),
        slot: 0,
    };
    org.execute(
        OrgCommand::Task(TaskCommand::Attach {
            task_id: later,
            file: atm_org::TaskFile {
                path: "/late.md".into(),
                kind: TaskFileKind::Brief,
                note: None,
            },
            by: owner(),
        }),
        now,
    )
    .await
    .unwrap();
    let head = org.status().unwrap();
    assert_eq!(org.snapshot().await.unwrap().messages().count(), 0);
    let next = tempfile::tempdir().unwrap();
    copy(dir.path(), next.path());
    cancel.cancel();
    let stop = CancellationToken::new();
    let reopened = OrgHandle::open(next.path().into(), stop.clone()).await;
    assert!(reopened
        .reads
        .as_ref()
        .unwrap()
        .notice_attempts
        .0
        .lock()
        .unwrap()
        .is_empty());
    assert_eq!(
        task_notice_recovery::run(
            reopened.clone(),
            tokio::time::Instant::now(),
            stop.child_token()
        )
        .await,
        Pass::Finished
    );
    let state = reopened.snapshot().await.unwrap();
    assert_eq!(
        state
            .owed_notices(None, None)
            .map(|(key, ..)| key)
            .collect::<Vec<_>>(),
        vec![refused_key]
    );
    let placed = state.notice_post(later_key).unwrap();
    assert_eq!(placed.content.attachments, ["/before.md"]);
    let wake = state.messages().next().unwrap();
    assert_eq!(wake.content.post, Some(placed.id));
    assert_eq!(state.messages().count(), 1);
    assert_eq!(reopened.status().unwrap(), head + 2);
    let attempts = reopened
        .reads
        .as_ref()
        .unwrap()
        .notice_attempts
        .0
        .lock()
        .unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[&refused_key].refused);
    stop.cancel();
}

fn copy(from: &std::path::Path, to: &std::path::Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

// Break caught: list pagination uses lexicographic IDs, silently truncates, or emits empty continuations.
#[test]
fn list_byte_and_count_pages_preserve_numeric_order_and_full_entries() {
    let mut state = OrgState::default();
    let now = chrono::Utc::now();
    for seq in 1..=600 {
        state
            .apply(seq, now, &OrgEvent::TaskCreated(created("é".repeat(512))))
            .unwrap();
    }
    let p: ListParams = serde_json::from_value(serde_json::json!({"limit":1000})).unwrap();
    let page = list(&state, &p).unwrap();
    assert!(page.tasks.len() > 400 && page.tasks.len() < 600);
    assert!(encoded_size(&page).unwrap() <= PAGE_BYTES);
    assert_eq!(page.tasks.get(8).unwrap().task_id.to_string(), "t9");
    assert_eq!(page.tasks.get(9).unwrap().task_id.to_string(), "t10");
    let after = page.next_after.clone().unwrap();
    let p: ListParams =
        serde_json::from_value(serde_json::json!({"after":after,"limit":1000})).unwrap();
    let rest = list(&state, &p).unwrap();
    assert_eq!(page.tasks.len() + rest.tasks.len(), 600);
    assert!(rest.next_after.is_none());
    let p: ListParams =
        serde_json::from_value(serde_json::json!({"after":"t8","limit":2})).unwrap();
    let page = list(&state, &p).unwrap();
    assert_eq!(
        page.tasks
            .iter()
            .map(|t| t.task_id.to_string())
            .collect::<Vec<_>>(),
        ["t9", "t10"]
    );
    assert_eq!(page.next_after.unwrap().to_string(), "t10");
    let mut huge = OrgState::default();
    huge.apply(
        1,
        now,
        &OrgEvent::TaskCreated(created("x".repeat(PAGE_BYTES))),
    )
    .unwrap();
    assert!(matches!(list(&huge,&p),Ok(ListResult { tasks, .. }) if tasks.is_empty()));
    let p: ListParams = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(matches!(list(&huge, &p), Err(TaskError::Refused(_))));
}

#[tokio::test]
async fn worker_assignment_receipt_freezes_files_without_stamping_a_direct_command() {
    let (dir, org, cancel) = org().await;
    let path = dir.path().join("brief.md").to_str().unwrap().to_owned();
    let task = "t3".parse::<TaskId>().unwrap();
    org.execute(
        OrgCommand::Task(TaskCommand::Attach {
            task_id: task.clone(),
            file: atm_org::TaskFile {
                path: path.clone(),
                kind: TaskFileKind::Brief,
                note: None,
            },
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let mut committed = org.committed.subscribe();
    let result = execute_mutation(org.clone(), owner_caller(), assign, |_| async {
        Ok(MessageId::new(777))
    })
    .await
    .unwrap();
    let fact = committed.try_recv().unwrap();
    assert_eq!(fact.kind, "task.assigned");
    assert_eq!(
        fact.body["owes"][0]["attachments"],
        serde_json::json!([path])
    );
    assert_eq!(fact.body["owes"][0]["purpose"], "brief");
    assert!(
        matches!(result.notification, Some(Notification::Queued { message_id }) if message_id == MessageId::new(777))
    );
    org.execute(
        OrgCommand::Task(TaskCommand::SetState {
            task_id: task,
            state: TaskState::Open,
            reason: None,
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let direct = committed.try_recv().unwrap();
    assert_eq!(direct.kind, "task.state_changed");
    assert!(direct.body.get("owes").is_none());
    compare_composer_history(durable::disk_facts(dir.path(), 0));
    cancel.cancel();
}

#[tokio::test]
async fn stamping_large_briefs_bounds_raw_tail_without_changing_live_refusal() {
    for (count, path_len, should_stamp) in [(33, 24, true), (63, 4096, true), (64, 4096, false)] {
        let (_dir, org, cancel) = org().await;
        let task = "t3".parse::<TaskId>().unwrap();
        for n in 0..count {
            org.execute(
                OrgCommand::Task(TaskCommand::Attach {
                    task_id: task.clone(),
                    file: atm_org::TaskFile {
                        path: format!("/{n:03}{}", "x".repeat(path_len - 4)),
                        kind: TaskFileKind::Brief,
                        note: None,
                    },
                    by: TaskActor {
                        who: Address::Owner,
                        manager_of: None,
                    },
                }),
                chrono::Utc::now(),
            )
            .await
            .unwrap();
        }
        let mut committed = org.committed.subscribe();
        let result = TaskHandle::new(org.clone())
            .mutate(owner_caller(), assign)
            .await
            .unwrap();
        let appended = committed.try_recv().unwrap();
        assert_eq!(appended.kind, "task.assigned");
        let size = serde_json::to_vec(&appended.body).unwrap().len();
        assert!(size <= 256 * 1024);
        if should_stamp {
            let files = appended.body["owes"][0]["attachments"].as_array().unwrap();
            assert_eq!(files.len(), count);
            if path_len == 4096 {
                assert!(size > 252 * 1024);
            }
        } else {
            assert!(appended.body.get("owes").is_none());
        }
        let read = org
            .tail(crate::org::watch::TailParams {
                after_seq: appended.seq - 1,
                limit: 1,
                topics: vec![],
            })
            .await
            .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].body, appended.body);
        assert!(
            matches!(result.notification, Some(Notification::Unconfirmed { error }) if error.message.contains("at most 32 attachments are allowed"))
        );
        assert!(committed.try_recv().is_err());
        let key = NoticeKey {
            fact: appended.seq,
            slot: 0,
        };
        let attempts = org
            .reads
            .as_ref()
            .unwrap()
            .notice_attempts
            .0
            .lock()
            .unwrap();
        if should_stamp {
            let diagnostic = attempts.get(&key).unwrap();
            assert!(diagnostic.refused);
            assert_eq!(diagnostic.reason, "at most 32 attachments are allowed");
        } else {
            assert!(attempts.is_empty());
        }
        cancel.cancel();
    }
}

// Break caught: clearing the whole stamp on overflow, refusing an exact-cap
// first slot, or keying/suppressing the overflow notice on the live path.
#[tokio::test]
async fn exact_cap_brief_survives_later_loss_slot_overflow() {
    if crate::eventlog::test_support::isolated(
        "org::tasks::tests::exact_cap_brief_survives_later_loss_slot_overflow",
    ) {
        return;
    }
    const CAP: usize = 256 * 1024;
    let (dir, org, cancel) = org().await;
    let now = chrono::Utc::now();
    let old = "p/other".parse::<atm_org::AgentId>().unwrap();
    org.execute(
        OrgCommand::Adopt {
            agent_id: old.clone(),
            pane: "%2".into(),
            session_id: None,
        },
        now,
    )
    .await
    .unwrap();
    let mut paths: Vec<_> = (0..64).map(|n| format!("/p/path-{n:02}")).collect();
    for p in &mut paths[..63] {
        p.push_str(&"x".repeat(4096 - p.len()));
    }
    let expected = |paths: &[String]| {
        serde_json::json!({
            "task_id": "t5", "agent_id": "p/worker", "by": "owner", "owes": [{
                "to": "p/worker", "purpose": "brief", "kind": "brief",
                "body": "Task t5 assigned: Work\nInspect the task: atm task get t5\nRead the attached brief files before starting.",
                "attachments": paths, "task": "t5"
            }]
        })
    };
    let pad = CAP - serde_json::to_vec(&expected(&paths)).unwrap().len();
    paths[63].push_str(&"x".repeat(pad));
    assert!(paths[63].len() < 4096);
    let expected = expected(&paths);
    assert_eq!(serde_json::to_vec(&expected).unwrap().len(), CAP);
    let mut input = created("Work".into());
    input.files = paths
        .into_iter()
        .map(|path| atm_org::TaskFile {
            path,
            kind: TaskFileKind::Brief,
            note: None,
        })
        .collect();
    org.execute(OrgCommand::Task(TaskCommand::Create(input)), now)
        .await
        .unwrap();
    let task_id: TaskId = "t5".parse().unwrap();
    org.execute(
        OrgCommand::Task(TaskCommand::Assign {
            task_id: task_id.clone(),
            agent_id: old,
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        now,
    )
    .await
    .unwrap();
    let segment = dir.path().join("log/events/00000001.jsonl");
    let prefix = std::fs::read(&segment).unwrap();
    let head = org.status().unwrap();
    assert_eq!(head, 6);

    let capture = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::sync::Mutex::new(capture.reopen().unwrap()))
            .finish(),
    );
    let result = TaskHandle::new(org.clone())
        .mutate(owner_caller(), |by| TaskCommand::Assign {
            task_id,
            agent_id: "p/worker".parse().unwrap(),
            by,
        })
        .await
        .unwrap();
    drop(subscriber);
    assert!(result.changed);
    assert!(matches!(
        result.notification,
        Some(Notification::Unconfirmed { error }) if error.message.contains("at most 32 attachments")
    ));

    let bytes = std::fs::read(segment).unwrap();
    let tail = bytes.strip_prefix(prefix.as_slice()).unwrap();
    let facts: Vec<serde_json::Value> = tail
        .strip_suffix(b"\n")
        .unwrap()
        .split(|b| *b == b'\n')
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    assert_eq!(facts.len(), 3);
    assert_eq!(facts[0]["kind"], "task.assigned");
    assert_eq!(facts[0]["seq"], 7);
    assert_eq!(
        serde_json::to_vec(&facts[0]["body"]).unwrap().len(),
        CAP,
        "must keep the exact-cap earlier slot and skip only the later one"
    );
    assert!(facts[0]["body"] == expected);
    assert_eq!(facts[1]["kind"], "channel.posted");
    assert_eq!(facts[1]["seq"], 8);
    assert!(facts[1]["body"].get("notice").is_none());
    assert_eq!(facts[1]["body"]["wake"], serde_json::json!(["p/other"]));
    assert_eq!(
        facts[1]["body"]["mentions"],
        serde_json::json!([{ "seat": "p/other" }])
    );
    assert_eq!(facts[2]["kind"], "msg.sent");
    assert_eq!(facts[2]["body"]["to"], "p/other");
    assert_eq!(facts[2]["body"]["post"], "m8");
    let raw = org
        .tail(crate::org::watch::TailParams {
            after_seq: head,
            limit: 1,
            topics: vec![],
        })
        .await
        .unwrap();
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].body, expected);
    let output = std::fs::read_to_string(capture.path()).unwrap();
    let warnings: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once("Task notice stamp exceeds body bound "))
        .map(|(_, fields)| fields)
        .collect();
    assert_eq!(warnings, ["fact=7 ordinal=1 purpose=\"lost\" bytes=262397"]);
    cancel.cancel();
}

#[tokio::test]
async fn keyed_live_brief_keeps_current_files_and_repeat_keeps_original_wake() {
    let (_dir, org, cancel) = org().await;
    let (requests, mut receive) = mpsc::channel(8);
    let proxy = OrgHandle {
        requests,
        ..org.clone()
    };
    let (entered, entry) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let real = org.clone();
    let forward = tokio::spawn(async move {
        let mut pause = Some((entered, gate));
        let mut committed = false;
        while let Some(request) = receive.recv().await {
            if matches!(&request, crate::org::Request::Execute { .. }) {
                committed = true;
            }
            if committed && matches!(&request, crate::org::Request::Snapshot(_)) {
                if let Some((entered, gate)) = pause.take() {
                    entered.send(()).unwrap();
                    gate.await.unwrap();
                }
            }
            real.submit(request).unwrap();
        }
    });
    let sender = org.clone();
    let worker = tokio::spawn(execute_mutation_keyed(
        proxy,
        owner_caller(),
        assign,
        move |content, key| enqueue(sender.clone(), content, key),
    ));
    entry.await.unwrap();
    let key = NoticeKey { fact: 4, slot: 0 };
    let snapshot = org.snapshot().await.unwrap();
    assert!(snapshot.notice_slot(key).unwrap().attachments.is_empty());
    assert!(snapshot.notice_post(key).is_none());
    org.execute(
        OrgCommand::Task(TaskCommand::Attach {
            task_id: "t3".parse().unwrap(),
            file: atm_org::TaskFile {
                path: "/after.md".into(),
                kind: TaskFileKind::Brief,
                note: None,
            },
            by: TaskActor {
                who: Address::Owner,
                manager_of: None,
            },
        }),
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    release.send(()).unwrap();
    let result = worker.await.unwrap().unwrap();
    assert!(
        matches!(result.notification, Some(Notification::Queued { message_id }) if message_id == MessageId::new(7))
    );
    let state = org.snapshot().await.unwrap();
    let original = state.notice_post(key).unwrap();
    assert_eq!(original.id, MessageId::new(6));
    assert_eq!(original.content.attachments, ["/after.md"]);
    let mut retry = notification(
        &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/worker".parse().unwrap(),
            by: Address::Owner,
            owes: vec![],
        }),
        &state,
    )
    .unwrap()
    .unwrap();
    retry.attachments = vec!["/different.md".into()];
    assert_eq!(
        enqueue(org.clone(), retry, Some(key)).await.unwrap(),
        MessageId::new(7)
    );
    assert_eq!(org.status().unwrap(), 7);
    assert_eq!(org.snapshot().await.unwrap().messages().count(), 1);
    forward.await.unwrap();
    cancel.cancel();
}

// Compare the complete notices and their recipes on the same prefix.
fn compare_composer_prefix(
    state: &OrgState,
    id: &TaskId,
    seq: u64,
    at: chrono::DateTime<chrono::Utc>,
    event: &OrgEvent,
) {
    let mut full = state.clone();
    full.apply(seq, at, event).unwrap();
    let before = state.task(id);
    let view = state.task_notice_after(event, at).unwrap().unwrap();
    let summarize = |rows: Result<Vec<(MessageContent, Recipe)>, TaskError>, source| {
        rows.unwrap_or_else(|error| {
            panic!(
                "{source} failed to compose {} {id} at {seq}: {error}",
                event.kind()
            )
        })
        .into_iter()
        .map(|(msg, recipe)| (msg, recipe.purpose, recipe.state, recipe.change))
        .collect::<Vec<_>>()
    };
    let expected = summarize(
        compose_notices(event, before, &|id| full.task(id)),
        "full fold",
    );
    let actual = summarize(
        compose_notices(event, before, &|id| view.task(id)),
        "after-image",
    );
    assert_eq!(actual, expected, "{} {id} at {seq}", event.kind());
}

fn fold_composer_prefix(
    state: &mut OrgState,
    seq: u64,
    at: chrono::DateTime<chrono::Utc>,
    event: &OrgEvent,
) {
    let id = match event {
        OrgEvent::TaskAssigned(e) => Some(&e.task_id),
        OrgEvent::TaskSubmitted(e) => Some(&e.task_id),
        OrgEvent::TaskVerdict(e) => Some(&e.task_id),
        OrgEvent::TaskStateChanged(e) => Some(&e.task_id),
        _ => None,
    };
    if let Some(id) = id {
        compare_composer_prefix(state, id, seq, at, event);
    }
    state.apply(seq, at, event).unwrap();
}

fn compare_composer_history(facts: impl IntoIterator<Item = crate::eventlog::Envelope>) {
    let mut state = OrgState::default();
    for fact in facts {
        if let Some(event) = OrgEvent::from_parts(&fact.kind, &fact.body).unwrap() {
            fold_composer_prefix(&mut state, fact.seq, fact.ts, &event);
        }
    }
}

#[test]
fn task_only_after_image_composes_the_full_fold_result_at_each_fixture_prefix() {
    let at = chrono::Utc::now();
    let compare = |state: &OrgState, id: &TaskId, seq, event: OrgEvent| {
        compare_composer_prefix(state, id, seq, at, &event);
    };
    for fixture in [
        include_str!("../../../atm-org/tests/fixtures/task_carry_back_rollback.jsonl"),
        include_str!("../../../atm-org/tests/fixtures/task_cost_log.jsonl"),
    ] {
        compare_composer_history(
            fixture
                .lines()
                .map(|line| serde_json::from_str(line).unwrap()),
        );
    }
    let id: TaskId = "t3".parse().unwrap();
    for assigned in [true, false] {
        let mut state = verdict_snapshot(TaskState::Working, assigned);
        let set = OrgEvent::TaskAssigned(atm_org::TaskAssigned {
            task_id: id.clone(),
            agent_id: "p/worker".parse().unwrap(),
            by: Address::Owner,
            owes: vec![],
        });
        compare(&state, &id, 100, set.clone());
        state.apply(100, at, &set).unwrap();
        for what in [TaskSubmission::Plan, TaskSubmission::Result] {
            let mut state = state.clone();
            let submit = OrgEvent::TaskSubmitted(atm_org::TaskSubmitted {
                task_id: id.clone(),
                what,
                files: vec![],
                by: "p/worker".parse().unwrap(),
                owes: vec![],
            });
            compare(&state, &id, 101, submit.clone());
            state.apply(101, at, &submit).unwrap();
            for verdict in [
                TaskVerdict::Accepted,
                TaskVerdict::ChangesRequested,
                TaskVerdict::Unknown,
            ] {
                compare(
                    &state,
                    &id,
                    102,
                    OrgEvent::TaskVerdict(verdict_fact(verdict)),
                );
            }
            for next in [TaskState::Working, TaskState::Open, TaskState::Cancelled] {
                compare(
                    &state,
                    &id,
                    102,
                    OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
                        task_id: id.clone(),
                        state: next,
                        reason: None,
                        by: Address::Owner,
                        owes: vec![],
                    }),
                );
            }
        }
    }
    for phase in [
        TaskState::Open,
        TaskState::Assigned,
        TaskState::Working,
        TaskState::Waiting,
        TaskState::Blocked,
        TaskState::ChangesRequested,
        TaskState::Submitted,
    ] {
        for has_holder in [true, false] {
            for related in [true, false] {
                let (state, id, review) = invalidation_context(20, phase, has_holder, related);
                compare(
                    &state,
                    &id,
                    28,
                    OrgEvent::TaskStateChanged(atm_org::TaskStateChanged {
                        task_id: id.clone(),
                        state: TaskState::Cancelled,
                        reason: None,
                        by: Address::Owner,
                        owes: vec![],
                    }),
                );
                compare(
                    &state,
                    &id,
                    28,
                    OrgEvent::TaskVerdict(TaskVerdictGiven {
                        task_id: id.clone(),
                        verdict: TaskVerdict::ChangesRequested,
                        review_task: Some(review),
                        note: None,
                        by: Address::Owner,
                        owes: vec![],
                    }),
                );
            }
        }
    }
}

// Break caught: treating replay's trust classification as a recorded attempt.
#[tokio::test]
async fn untrusted_notice_only_reports_a_failure_after_the_pass_reaches_it() {
    check_untrusted_notice_pass(1, false).await;
}

#[tokio::test]
async fn untrusted_notice_beyond_exact_max_stop_is_never_reported_as_tried() {
    check_untrusted_notice_pass(9_007_199_254_740_991 - 3, true).await;
}

async fn check_untrusted_notice_pass(base: u64, exhausted: bool) {
    use crate::org::task_notice_recovery::{self, Pass};
    use std::io::Write;

    let (seed, org, stop, task_id) = org_with_origin(Some(base)).await;
    let fact = org.status().unwrap() + 1;
    let fixture = tempfile::tempdir().unwrap();
    copy(seed.path(), fixture.path());
    stop.cancel();
    let name = format!("{base:08}.jsonl");
    let segment = fixture.path().join("log/events").join(&name);
    let assigned = crate::eventlog::Envelope {
        seq: fact,
        ts: chrono::Utc::now(),
        kind: "task.assigned".into(),
        body: serde_json::json!({
            "task_id": task_id, "agent_id": "p/worker", "by": "owner", "owes": [
                {"to": "p/worker", "purpose": "brief", "kind": "brief", "body": "brief",
                 "attachments": [], "task": task_id},
                {"to": "owner", "purpose": "changed", "kind": "note", "body": "untrusted recipe",
                 "attachments": [], "task": task_id, "change": "assigned"}
            ]
        }),
    };
    let mut bytes = serde_json::to_vec(&assigned).unwrap();
    bytes.push(b'\n');
    std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    let prefix = std::fs::read(&segment).unwrap();

    for _ in 0..if exhausted { 2 } else { 1 } {
        let live = tempfile::tempdir().unwrap();
        copy(fixture.path(), live.path());
        let stop = CancellationToken::new();
        let org = OrgHandle::open(live.path().into(), stop.clone()).await;
        assert_eq!(org.status().unwrap(), fact);
        let tasks = TaskHandle::new(org.clone());
        let page = || {
            tasks.get(
                owner_caller(),
                GetParams {
                    task_id: task_id.clone(),
                    notices_after: Some(NoticeCursor::Start),
                },
            )
        };
        let slot = |ordinal, to, purpose| {
            serde_json::json!({
                "fact": fact, "slot": ordinal, "task": task_id, "to": to, "purpose": purpose
            })
        };
        let mut brief = slot(0, "p/worker", "brief");
        let mut changed = slot(1, "owner", "changed");
        let before = page().await.unwrap();
        if !exhausted {
            assert_eq!(
                before["notices"],
                serde_json::json!({
                    "owed": 2, "rows": [brief, changed], "omitted": 0
                }),
                "unreached slots must omit tried"
            );
        }
        assert_eq!(
            task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
                .await,
            Pass::Incomplete
        );
        let after = page().await.unwrap();
        if exhausted {
            brief["tried"] = serde_json::json!({"failed": "journal exhausted"});
            assert_eq!(
                after["notices"],
                serde_json::json!({
                    "owed": 2, "rows": [brief, changed], "omitted": 0
                }),
                "known exhaustion stopped before slot 1"
            );
            let result = tasks
                .mutate(owner_caller(), |_| {
                    TaskCommand::Create(created("not appended at MAX".into()))
                })
                .await;
            assert!(matches!(
                result,
                Err(TaskError::Organisation(OrgServiceError::JournalExhausted))
            ));
            assert_eq!(org.status().unwrap(), 9_007_199_254_740_991);
            let events = live.path().join("log/events");
            let segments: Vec<_> = std::fs::read_dir(&events)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|file| file != ".lock")
                .collect();
            assert_eq!(segments, [std::ffi::OsString::from(&name)]);
            assert_eq!(std::fs::read(events.join(&name)).unwrap(), prefix);
        } else {
            changed["tried"] = serde_json::json!({"failed": "untrusted task notice recipe"});
            assert_eq!(
                after["notices"],
                serde_json::json!({"owed": 1, "rows": [changed], "omitted": 0})
            );
            assert_eq!(org.status().unwrap(), fact + 2);
        }
        stop.cancel();
    }
}

#[test]
fn notice_only_pages_advance_after_the_prior_slot_was_paid() {
    let mut state = verdict_snapshot(TaskState::Assigned, true);
    let when = chrono::Utc::now();
    let task_id: TaskId = "t3".parse().unwrap();
    for seq in 100..220 {
        state
            .apply(
                seq,
                when,
                &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
                    task_id: task_id.clone(),
                    agent_id: "p/worker".parse().unwrap(),
                    by: Address::Owner,
                    owes: vec![OwedNotice {
                        purpose: "🙂".repeat(128),
                        to: "p/worker".parse().unwrap(),
                        kind: MessageKind::Note,
                        body: "internal text".into(),
                        attachments: vec!["/internal.md".into()],
                        task: task_id.clone(),
                        state: None,
                        change: None,
                        prior: None,
                    }],
                }),
            )
            .unwrap();
    }
    let first = get(&state, &task_id, Some(NoticeCursor::Start), None, when).unwrap();
    assert!(first.get("task").is_none());
    assert_eq!(first["notices"]["owed"], 120);
    assert_eq!(first["notices"]["omitted"], 20);
    let last = NoticeKey { fact: 199, slot: 0 };
    assert_eq!(
        first["notices"]["next_after"],
        serde_json::json!({"fact":199,"slot":0})
    );
    let rows = first["notices"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 100);
    assert!(rows
        .iter()
        .all(|r| r["purpose"].as_str().unwrap().len() <= 256
            && r.get("body").is_none()
            && r.get("attachments").is_none()));
    state
        .apply(
            241,
            when,
            &OrgEvent::ChannelPosted(atm_org::PostContent {
                channel: "p/worker+owner".to_string().into(),
                author: Address::Owner,
                session_id: None,
                kind: MessageKind::Note,
                body: "from another version".into(),
                attachments: vec![],
                task: Some(task_id.clone()),
                thread: None,
                mentions: vec![],
                wake: vec![],
                route: false,
                decision: None,
                client_key: None,
                notice: Some(last),
                also_in_chat: false,
            }),
        )
        .unwrap();
    let second = get(
        &state,
        &task_id,
        Some(NoticeCursor::After(last)),
        None,
        when,
    )
    .unwrap();
    let notices = &second["notices"];
    assert_eq!(notices["owed"], 119);
    assert_eq!(notices["omitted"], 0);
    let rows = notices["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 20);
    assert_eq!(rows[0]["fact"], 200);
    assert!(notices.get("next_after").is_none());
}

#[test]
fn inline_notice_bytes_never_truncate_legacy_detail_and_start_can_always_advance() {
    let now = chrono::Utc::now();
    let id: TaskId = "t3".parse().unwrap();
    let worker: AgentId = "p/worker".parse().unwrap();
    let state = |title_bytes, count: u64| {
        let mut state = OrgState::default();
        for (seq, fact) in [
            OrgEvent::ProjectRegistered {
                project_id: worker.project.clone(),
                root: "/p".into(),
            },
            OrgEvent::AgentAdopted {
                agent_id: worker.clone(),
                pane: "%1".into(),
                session_id: None,
            },
            OrgEvent::TaskCreated(created("x".repeat(title_bytes))),
        ]
        .into_iter()
        .enumerate()
        {
            state
                .apply(u64::try_from(seq).unwrap() + 1, now, &fact)
                .unwrap();
        }
        for seq in 4..4 + count {
            state
                .apply(
                    seq,
                    now,
                    &OrgEvent::TaskAssigned(atm_org::TaskAssigned {
                        task_id: id.clone(),
                        agent_id: worker.clone(),
                        by: Address::Owner,
                        owes: vec![OwedNotice {
                            to: Address::Agent(worker.clone()),
                            purpose: "brief".into(),
                            kind: MessageKind::Brief,
                            body: "never shown".into(),
                            attachments: vec!["/private.md".into()],
                            task: id.clone(),
                            state: None,
                            change: None,
                            prior: None,
                        }],
                    }),
                )
                .unwrap();
        }
        state
    };
    let base = |state: &OrgState| {
        let task = state.task(&id).unwrap().clone();
        let usage = state.task_cost(&id, now).unwrap();
        serde_json::json!({"task":task,"usage":usage})
    };
    let overhead = encoded_size(&base(&state(0, 3))).unwrap();
    let diagnostics = NoticeAttempts::default();
    for (key, refused) in [(4, true), (5, false)] {
        diagnostics.0.lock().unwrap().insert(
            NoticeKey { fact: key, slot: 0 },
            NoticeFailure {
                refused,
                reason: "\u{1b}é".repeat(300),
            },
        );
    }
    for (slack, rows) in [
        (20_000, Some(3)),
        (3_500, Some(1)),
        (140, Some(0)),
        (0, None),
    ] {
        let state = state(PAGE_BYTES - overhead - slack, 3);
        let mut ordinary = get(&state, &id, None, Some(&diagnostics), now).unwrap();
        assert!(encoded_size(&ordinary).unwrap() <= PAGE_BYTES);
        let notices = ordinary.as_object_mut().unwrap().remove("notices");
        assert_eq!(ordinary, base(&state));
        assert_eq!(
            notices
                .as_ref()
                .map(|v| v["rows"].as_array().unwrap().len()),
            rows,
            "slack={slack}"
        );
        if rows == Some(0) {
            assert_eq!(notices.unwrap()["next_after"], "start");
        }
    }
    let state = state(PAGE_BYTES - overhead + 1, 3);
    assert!(matches!(
        get(&state, &id, None, Some(&diagnostics), now),
        Err(TaskError::Refused(_))
    ));
    let standalone = get(
        &state,
        &id,
        Some(NoticeCursor::Start),
        Some(&diagnostics),
        now,
    )
    .unwrap();
    assert!(encoded_size(&standalone).unwrap() <= PAGE_BYTES);
    let rows = standalone["notices"]["rows"].as_array().unwrap();
    assert!(rows[0]["tried"].get("refused").is_some());
    assert!(rows[1]["tried"].get("failed").is_some());
    assert!(rows[2].get("tried").is_none());
    assert!(
        !standalone.to_string().contains("never shown")
            && !standalone.to_string().contains("/private.md")
    );
    let end = get(
        &state,
        &id,
        Some(NoticeCursor::After(NoticeKey {
            fact: 1000,
            slot: 0,
        })),
        None,
        now,
    )
    .unwrap();
    assert_eq!(
        end["notices"],
        serde_json::json!({"owed":3,"rows":[],"omitted":0})
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "profile in an optimized seal with ATM_SYNTHETIC_STAMP_JOURNAL set to the generated mixed fixture"]
fn profile_task_notice_stamp() {
    use std::hint::black_box;
    use std::io::{BufRead, BufReader};
    use std::time::Instant;

    fn resident_kib() -> (i64, i64) {
        let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        let field = |name| {
            rollup
                .lines()
                .find_map(|line| {
                    line.strip_prefix(name)?
                        .split_whitespace()
                        .next()?
                        .parse()
                        .ok()
                })
                .unwrap()
        };
        (field("Rss:"), field("Anonymous:"))
    }

    let fixture = std::env::var("ATM_SYNTHETIC_STAMP_JOURNAL").unwrap();
    let mut state = OrgState::default();
    let mut seq = 0;
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for line in BufReader::new(std::fs::File::open(fixture).unwrap()).lines() {
        let envelope: crate::eventlog::Envelope = serde_json::from_str(&line.unwrap()).unwrap();
        assert_eq!(envelope.seq, seq + 1);
        seq = envelope.seq;
        let event = OrgEvent::from_parts(&envelope.kind, &envelope.body)
            .unwrap()
            .unwrap();
        state.apply(seq, envelope.ts, &event).unwrap();
        *counts.entry(envelope.kind).or_default() += 1;
    }
    assert_eq!(seq, 440_000);
    assert_eq!(counts["channel.posted"], 73_333);
    assert_eq!(counts["msg.sent"], 73_333);
    let now = chrono::Utc::now();
    let id = "t3".parse().unwrap();
    let assignment = OrgEvent::TaskAssigned(atm_org::TaskAssigned {
        task_id: id,
        agent_id: "p/b".parse().unwrap(),
        by: Address::Owner,
        owes: vec![],
    });
    let expected_files = [
        "/p/brief-0.md",
        "/p/brief-1.md",
        "/p/brief-2.md",
        "/p/brief-3.md",
    ];
    let mut elapsed = Vec::new();
    // Check anonymous first-touch RSS for copied state, keeping the stamped
    // output live. Also report total and non-anonymous (file-backed) deltas.
    let (base_rss, base_anon) = resident_kib();
    let (mut rss_delta, mut anon_delta) = (0, 0);
    let mut exact_slots = true;
    for index in 0..210 {
        let mut event = assignment.clone();
        let start = Instant::now();
        let before = state.task(&"t3".parse().unwrap()).cloned();
        let skipped =
            stamp_notice_slots(black_box(&state), &mut event, before.as_ref(), now).unwrap();
        black_box((&event, &skipped));
        drop(before);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        if index == 0 {
            let (rss, anonymous) = resident_kib();
            (rss_delta, anon_delta) = (rss - base_rss, anonymous - base_anon);
        }
        if index >= 10 {
            elapsed.push(elapsed_ms);
        }
        exact_slots &= skipped.is_empty()
            && slots(&mut event).is_some_and(
                |slots| matches!(slots.as_slice(), [slot] if slot.attachments == expected_files),
            );
    }
    let file_delta = rss_delta - anon_delta;
    println!("facts={seq} counts={counts:?} baseline_rss_kib={base_rss} baseline_anonymous_kib={base_anon} stamp_delta_rss_kib={rss_delta} stamp_delta_anonymous_kib={anon_delta} stamp_delta_file_backed_kib={file_delta}");
    println!("all_ms_in_order={elapsed:?}");
    elapsed.sort_by(f64::total_cmp);
    let p99 = elapsed[197];
    println!(
        "whole stamp p50_ms={:.6} p99_ms={p99:.6} max_ms={:.6}",
        elapsed[99], elapsed[199]
    );
    assert!(
        exact_slots,
        "expected one stamped slot with all four brief files"
    );
    assert!(
        anon_delta <= 1024,
        "cold anonymous stamp delta crossed 1 MiB"
    );
    assert!(p99 <= 20.0, "full stamp exceeded p99 limit");
}
