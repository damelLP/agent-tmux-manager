// Budget tests share T3's in-memory actor/registry rig, never real socket I/O.

async fn deadline_task(rig: &Rig, creator: Address, deadline: i64) -> TaskId {
    let made = rig.run(OrgCommand::Task(TaskCommand::Create(TaskCreated {
        project_id: None, title: "Budgeted work".into(), kind: TaskKind::Work, creator,
        parent: None, judges: None, measure: TaskMeasure::Owner,
        budget: Some(atm_org::TaskBudget { cost: None, turns: None, deadline: Some(at(deadline)) }),
        files: vec![], rests_on: None,
    }))).await;
    format!("t{}", made.first().unwrap().seq).parse().unwrap()
}

fn budgets_only(rig: &Rig) -> tokio::task::JoinHandle<()> {
    let off = parse_reminder_settings("[reminder]\nenabled=false").unwrap();
    tokio::spawn(run(rig.org.clone(), rig.rows.subscribe(), off, rig.clock(), rig.cancel.clone()))
}

// Break caught: the main commit receive ignores a decision overrule that
// reopens accepted work, leaving its budget deadline without a timer.
#[tokio::test(start_paused = true)]
async fn budget_overrule_rearms_an_accepted_tasks_deadline() {
    overrule_deadline(false).await;
}

// Break caught: a ready registry row selects the commit-drain path, where
// ignoring the same overrule would also leave the deadline unscheduled.
#[tokio::test(start_paused = true)]
async fn budget_overrule_rearms_with_a_ready_registry_row() {
    overrule_deadline(true).await;
}

async fn overrule_deadline(registry_ready: bool) {
    use atm_org::{DecisionCommand, DecisionId, DecisionKind, DecisionRequest,
        DecisionResolution, ProvisionalChoice, TaskSubmission, TaskVerdict};

    let mut rig = Rig::new().await;
    let requested = rig.run(OrgCommand::Decision(DecisionCommand::Request(DecisionRequest {
        requester: Address::Agent(agent("lead")), kind: DecisionKind::Policy,
        title: "Choose the approach".into(), context: String::new(), files: vec![],
        options: vec!["small".into(), "large".into()], recommended: Some("small".into()),
        may_be_undone: true, changes_intent: true, deadline: None,
    }))).await;
    let decision = DecisionId::new(requested.first().unwrap().seq);
    let made = rig.run(OrgCommand::Task(TaskCommand::Create(TaskCreated {
        project_id: None, title: "Accepted budgeted work".into(), kind: TaskKind::Work, creator: Address::Owner,
        parent: None, judges: None, measure: TaskMeasure::Owner,
        budget: Some(atm_org::TaskBudget { cost: None, turns: None, deadline: Some(at(30)) }),
        files: vec![], rests_on: Some(decision),
    }))).await;
    let task: TaskId = format!("t{}", made.first().unwrap().seq).parse().unwrap();
    let owner = TaskActor { who: Address::Owner, manager_of: None };
    rig.run(OrgCommand::Task(TaskCommand::Assign {
        task_id: task.clone(), agent_id: agent("build"), by: owner.clone(),
    })).await;
    rig.run(OrgCommand::Task(TaskCommand::Submit {
        task_id: task.clone(), what: TaskSubmission::Result, files: vec![],
        by: TaskActor { who: Address::Agent(agent("build")), manager_of: None },
    })).await;
    rig.run(OrgCommand::Task(TaskCommand::Verdict {
        task_id: task.clone(), verdict: TaskVerdict::Accepted, review_task: None,
        note: None, by: owner,
    })).await;
    rig.run(OrgCommand::Decision(DecisionCommand::TakeProvisionally(ProvisionalChoice {
        decision_id: decision, option: "small".into(), by: Address::System, relayed_by: None,
    }))).await;
    assert_eq!(rig.state().await.task(&task).unwrap().state, TaskState::Accepted);
    assert_eq!(rig.now(), at(0));

    let scheduler = run(rig.org.clone(), rig.rows.subscribe(), None::<ReminderSettings>,
        rig.clock(), rig.cancel.clone());
    tokio::pin!(scheduler);
    // Reading this row proves startup reconciliation finished with no wake.
    // Keep the future unpolled while the real actor commits the overrule, so
    // both selection paths can be exercised without a scheduling race.
    tokio::select! {
        biased;
        () = &mut scheduler => panic!("scheduler stopped before startup"),
        () = rig.report(working("s1")) => {}
    }
    let overruled = rig.run(OrgCommand::Decision(DecisionCommand::Resolve(DecisionResolution {
        decision_id: decision, option: "large".into(), by: Address::Owner,
        note: None, standing_rule: false,
    }))).await;
    assert_eq!(overruled.len(), 1);
    let overruled = overruled.first().unwrap();
    assert_eq!(overruled.kind, "decision.overruled");
    assert_eq!(rig.state().await.task(&task).unwrap().state, TaskState::Open);
    if registry_ready {
        rig.rows.send(working("s1")).unwrap();
    }
    let (_, note, when) = tokio::select! {
        biased;
        () = &mut scheduler => panic!("scheduler stopped before the budget note"),
        sent = rig.sent() => sent,
    };
    assert_eq!(when, at(30));
    assert_eq!(note.task, Some(task));
    assert_eq!(note.to, Address::Owner);
    assert!(note.body.contains("crossed a budget limit"));
    assert_eq!(rig.count("msg.sent"), 1);
    assert_eq!(rig.count("task.reminded"), 0);
    assert!(rig.log.lock().unwrap().iter()
        .filter(|event| event.seq > overruled.seq)
        .all(|event| !event.kind.starts_with("task.")),
        "no later task event may repair the missing overrule wake");
}

// Break caught: a due, permanently unwritable budget alert rearms its retry.
#[tokio::test]
async fn terminal_prefix_budget_alert_does_not_arm_a_retry() {
    if crate::eventlog::test_support::isolated(
        "org::task_reminder::tests::terminal_prefix_budget_alert_does_not_arm_a_retry",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let events = dir.path().join("log/events");
    std::fs::create_dir_all(&events).unwrap();
    std::fs::write(events.join("9007199254740991.jsonl"), []).unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let made = org.execute(OrgCommand::Task(TaskCommand::Create(TaskCreated {
        project_id: None, title: "Last task".into(), kind: TaskKind::Work,
        creator: Address::Owner, parent: None, judges: None, measure: TaskMeasure::Owner,
        budget: Some(atm_org::TaskBudget { cost: None, turns: None, deadline: Some(at(30)) }),
        files: vec![], rests_on: None,
    })), at(0)).await.unwrap();
    assert_eq!(made[0].seq, 9_007_199_254_740_991);
    assert_eq!(budget_wake(&org, &|| at(29)).await, Some(at(30)));
    assert_eq!(budget_wake(&org, &|| at(30)).await, None, "terminal budget pass rearmed a retry");
    assert_eq!(org.status().unwrap(), made[0].seq);
    assert_eq!(org.snapshot().await.unwrap().messages().count(), 0);
    cancel.cancel();
}

// Break caught: deadlines depend on a registry turn end instead of their timer.
#[tokio::test(start_paused = true)]
async fn budget_deadline_wakes_without_a_registry_turn() {
    let mut rig = Rig::new().await;
    let task = deadline_task(&rig, Address::Owner, 30).await;
    let before = rig.state().await.task(&task).unwrap().clone();
    rig.schedule();
    let (_, note, when) = rig.sent().await;
    assert_eq!(when, at(30));
    assert_eq!(note.task, Some(task.clone()));
    assert_eq!(note.from, Address::System);
    assert_eq!(note.to, Address::Owner);
    assert!(note.body.contains("crossed a budget limit"));
    assert_eq!(rig.state().await.task(&task), Some(&before));
    assert_eq!(rig.count("task.reminded"), 0);
}

// Break caught: disabling reminders also disables deadlines; event changes
// fail to rearm an existing later timer or discard its original deadline.
#[tokio::test(start_paused = true)]
async fn budget_reminders_off_rearms_for_an_earlier_task_deadline() {
    let mut rig = Rig::new().await;
    let later = deadline_task(&rig, Address::Owner, 90).await;
    budgets_only(&rig);
    rig.report(working("s1")).await; // scheduler has entered its event loop
    let earlier = deadline_task(&rig, Address::Owner, 30).await;
    let (_, first, when) = rig.sent().await;
    assert_eq!(first.task, Some(earlier));
    assert_eq!(when, at(30));
    let (_, second, when) = rig.sent().await;
    assert_eq!(second.task, Some(later));
    assert_eq!(when, at(90));
    assert_eq!(rig.count("task.reminded"), 0);
}

// Break caught: clearing missed registry observations discards budget timing.
#[tokio::test(start_paused = true)]
async fn budget_registry_lag_never_discards_task_deadlines() {
    let mut rig = Rig::new().await;
    let task = deadline_task(&rig, Address::Owner, 30).await;
    let (rows, receiver) = broadcast::channel(2);
    tokio::spawn(run(rig.org.clone(), receiver, None::<ReminderSettings>, rig.clock(), rig.cancel.clone()));
    for _ in 0..5 { rows.send(working("s1")).unwrap(); }
    let (_, note, when) = rig.sent().await;
    assert_eq!(note.task, Some(task));
    assert_eq!(when, at(30));
}

// Break caught: the earlier budget timer consumes a reminder's independent
// wait, or a reminder's message suppresses the later budget deadline.
#[tokio::test(start_paused = true)]
async fn budget_and_reminder_keep_their_independent_wakes() {
    for deadline in [30, 90] {
        let mut rig = Rig::new().await;
        let task = deadline_task(&rig, Address::Owner, deadline).await;
        rig.run(OrgCommand::Task(TaskCommand::Assign {
            task_id: task.clone(), agent_id: agent("build"),
            by: TaskActor { who: Address::Owner, manager_of: None },
        })).await;
        rig.schedule();
        rig.turn("s1").await;
        let (_, first, first_at) = rig.sent().await;
        let (_, second, second_at) = rig.sent().await;
        assert_eq!(first_at, at(deadline.min(DELAY)));
        assert_eq!(second_at, at(deadline.max(DELAY)));
        let (budget, reminder) = if deadline < DELAY { (first, second) } else { (second, first) };
        assert_eq!(budget.to, Address::Owner);
        assert!(budget.body.contains("crossed a budget limit"));
        assert_eq!(reminder.to, Address::Agent(agent("build")));
        assert!(reminder.body.contains("Your turn ended"));
        assert_eq!(rig.count("task.reminded"), 1);
        assert_eq!(rig.count("msg.sent"), 2);
    }
}

// Break caught: restart resends the canonical note after delivery/read/failure,
// or a state change re-arms a once-per-task budget alert.
#[tokio::test(start_paused = true)]
async fn budget_restart_retains_queued_delivered_read_and_failed_latches() {
    for outcome in ["queued", "delivered", "read", "failed"] {
        let mut rig = Rig::new().await;
        let task = deadline_task(&rig, Address::Agent(agent("lead")), -1).await;
        let scheduler = budgets_only(&rig);
        let (message_id, _, _) = rig.sent().await;
        if matches!(outcome, "delivered" | "read") {
            rig.run(OrgCommand::Delivered { message_id, session_id: sid("lead-1"), confirmation: "observed".into() }).await;
        }
        if outcome == "read" {
            rig.run(OrgCommand::ReadMessages { who: Address::Agent(agent("lead")), message_ids: vec![message_id] }).await;
        }
        if outcome == "failed" {
            rig.run(OrgCommand::DeliveryFailed { message_id, reason: "gave up".into(), final_failure: true }).await;
        }
        rig.run(OrgCommand::Task(TaskCommand::Assign {
            task_id: task, agent_id: agent("build"), by: TaskActor { who: Address::Owner, manager_of: None },
        })).await;
        let state = rig.state().await;
        rig.cancel.cancel();
        scheduler.await.unwrap();
        let mut after = Rig::over(state, rig.log.clone(), None).await;
        budgets_only(&after);
        let sentinel = deadline_task(&after, Address::Owner, 1).await;
        let (_, note, _) = after.sent().await;
        assert_eq!(note.task, Some(sentinel), "{outcome}: old task was already notified");
        assert_eq!(after.count("msg.sent"), 2, "{outcome}");
    }
}

// Break caught: an enqueue failure sets an in-memory latch or prevents startup
// catch-up after the organisation writer becomes available on restart.
#[tokio::test(start_paused = true)]
async fn budget_failed_append_is_recovered_by_the_next_daemon() {
    let rig = Rig::new().await;
    let task = deadline_task(&rig, Address::Owner, -1).await;
    let failing = Rig::over(rig.state().await, rig.log.clone(), Some("msg.sent")).await;
    let mut health = failing.org.health.clone();
    let scheduler = budgets_only(&failing);
    health.wait_for(Result::is_err).await.unwrap();
    assert_eq!(failing.count("msg.sent"), 0);
    failing.cancel.cancel();
    scheduler.await.unwrap();
    let state = failing.log.lock().unwrap().iter().fold(OrgState::default(), |mut state, envelope| {
        let event = OrgEvent::from_parts(&envelope.kind, &envelope.body).unwrap().unwrap();
        state.apply(envelope.seq, envelope.ts, &event).unwrap();
        state
    });
    let mut after = Rig::over(state, failing.log.clone(), None).await;
    budgets_only(&after);
    let (_, note, _) = after.sent().await;
    assert_eq!(note.task, Some(task));
    assert_eq!(after.count("msg.sent"), 1);
}

// Break caught: a committed enqueue whose reply times out is blindly resent.
// Only the command reply is held; the real actor still decides/appends/applies.
#[tokio::test(start_paused = true)]
async fn budget_lost_enqueue_reply_is_resnapshotted_before_retry() {
    let mut rig = Rig::new().await;
    let first = deadline_task(&rig, Address::Owner, -1).await;
    let (requests, mut receive) = mpsc::channel(64);
    let proxy = OrgHandle {
        requests, health: rig.org.health.clone(),
        committed: rig.org.committed.clone(), reads: None,
    };
    let actor = rig.org.clone();
    let cancel = rig.cancel.clone();
    let started = rig.started;
    let (retried, mut retries) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held_reply = None;
        loop {
            let request = tokio::select! {
                () = cancel.cancelled() => break,
                request = receive.recv() => match request { Some(request) => request, None => break },
            };
            match request {
                super::super::Request::Snapshot(reply) => {
                    if held_reply.is_some() {
                        let _ = retried.send(t0() + TimeDelta::from_std(started.elapsed()).unwrap());
                    }
                    if let Ok(state) = actor.snapshot().await { let _ = reply.send(state); }
                },
                request @ (super::super::Request::AccountingAck(_)
                    | super::super::Request::QueueSave(..)
                    | super::super::Request::RouteEntries(_)
                    | super::super::Request::FindRegistration(..)
                    | super::super::Request::RecipientAt(..)
                    | super::super::Request::HealthyFence(_)
                    | super::super::Request::NoticeBatch { .. }) => {
                    actor.requests.send(request).await.unwrap();
                },
                super::super::Request::SnapshotAt(reply) => {
                    let _ = reply.send(actor.snapshot_at().await);
                },
                super::super::Request::PaneAdmissions(reply) => {
                    if let Ok(panes) = actor.pane_admissions().await { let _ = reply.send(panes); }
                },
                super::super::Request::ReleaseServers(reply) => {
                    if let Ok(servers) = actor.release_servers().await { let _ = reply.send(servers); }
                },
                #[cfg(all(target_os = "linux", feature = "peer-directory"))]
                request @ (super::super::Request::PeerDiagnostic(..)
                | super::super::Request::OwnPeerSeats(..)
                | super::super::Request::PeerHello(..)) => {
                    actor.requests.send(request).await.unwrap();
                },
                #[cfg(all(target_os = "linux", feature = "peer-directory"))]
                super::super::Request::PeerSeat(pane, id, reply) => {
                    if let Ok(seat) = actor.peer_seat(pane, id).await { let _ = reply.send(seat); }
                }
                #[cfg(all(target_os = "linux", feature = "peer-directory"))]
                super::super::Request::ReceivePeer(note, reply) => {
                    let _ = reply.send(actor.receive_peer(note).await);
                },
                super::super::Request::ReportSnapshot(reply) => {
                    if let Ok(snapshot) = actor.report_snapshot().await { let _ = reply.send(snapshot); }
                },
                super::super::Request::Execute { command, now, caller_pane, stamp_notices, reply } => {
                    let lose = held_reply.is_none() && matches!(command.as_ref(), OrgCommand::SendMessage(_));
                    let result = actor.execute_receipt(*command, now, caller_pane, stamp_notices).await;
                    if lose { held_reply = Some(reply); } else { let _ = reply.send(result); }
                },
            }
        }
    });
    tokio::spawn(run(proxy, rig.rows.subscribe(), None::<ReminderSettings>, rig.clock(), rig.cancel.clone()));
    let (_, note, _) = rig.sent().await;
    assert_eq!(note.task, Some(first));
    // The actor-handle response budget is six virtual seconds. Retry is one
    // second after that failure, not one second after the original pass began.
    let retried_at = tokio::time::timeout(GUARD, retries.recv()).await.unwrap().unwrap();
    assert_eq!(retried_at, at(7));
    let sentinel = deadline_task(&rig, Address::Owner, 10).await;
    let (_, note, when) = rig.sent().await;
    assert_eq!(note.task, Some(sentinel), "the timed-out committed note was not resent");
    assert_eq!(when, at(10));
    assert_eq!(rig.count("msg.sent"), 2);
}

// Break caught: a later restart judges a terminal task against the current
// clock instead of when it finished, or a budget notification stops new work.
#[tokio::test(start_paused = true)]
async fn budget_early_finish_stays_quiet_and_alerted_tasks_can_keep_working() {
    let mut rig = Rig::new().await;
    let early = deadline_task(&rig, Address::Owner, 30).await;
    rig.run(OrgCommand::Task(TaskCommand::SetState {
        task_id: early, state: TaskState::Cancelled, reason: None,
        by: TaskActor { who: Address::Owner, manager_of: None },
    })).await;
    let due = deadline_task(&rig, Address::Owner, 60).await;
    budgets_only(&rig);
    let (_, note, when) = rig.sent().await;
    assert_eq!(note.task, Some(due.clone()));
    assert_eq!(when, at(60));
    rig.run(OrgCommand::Task(TaskCommand::Assign {
        task_id: due.clone(), agent_id: agent("build"),
        by: TaskActor { who: Address::Owner, manager_of: None },
    })).await;
    rig.set(&due, TaskState::Working, None, "build").await;
    assert_eq!(rig.state().await.task(&due).unwrap().state, TaskState::Working);
    assert_eq!(rig.count("msg.sent"), 1);
}
