//! One-way Pi frames reach the genuine registry/accounting boundary, even
//! while eligibility writes wait or are refused for the whole process run.
use super::*;
use crate::org::{messages::MessageHandle, EventWatch};
use atm_core::{Harness, Money, SessionStatus};
use atm_org::{reminder::ReminderSettings, MessageId};

#[derive(Clone, Copy)]
struct Seat {
    name: &'static str,
    pane: &'static str,
    pid: u32,
}

const WORKER: Seat = Seat {
    name: "worker",
    pane: "%7",
    pid: 401,
};
const OTHER: Seat = Seat {
    name: "other",
    pane: "%9",
    pid: 402,
};
const DELAY: Duration = Duration::from_secs(1);

impl Seat {
    fn id(self) -> SessionId {
        SessionId::new(self.name)
    }

    async fn event(self, client: &mut Client, event: &str, payload: Value, usage: Value) {
        let mut data = json!({
            "event":event, "payload":payload, "session_id":self.name, "pid":self.pid,
            "tmux_pane":self.pane,
        });
        if !usage.is_null() {
            data["usage"] = usage;
        }
        client.send(ClientMessage::pi_event(data)).await;
    }

    async fn setup(self, rig: &Rig) -> TaskId {
        rig.services
            .registry
            .register_discovered(
                self.id(),
                self.pid,
                rig.dir.path().into(),
                Some(self.pane.into()),
                Harness::Pi,
            )
            .await
            .unwrap();
        let task = rig
            .task(
                self.name,
                Address::Owner,
                Some(TaskBudget {
                    cost: Some(Money::from_usd(0.2)),
                    turns: None,
                    deadline: None,
                }),
            )
            .await;
        rig.run(OrgCommand::Task(assign(&task, &format!("p/{}", self.name))))
            .await;
        task
    }

    async fn end_turn(self, rig: &Rig, client: &mut Client) {
        self.event(client, "atm_idle", json!({}), Value::Null).await;
        client.send(ClientMessage::ping(44)).await;
        assert!(matches!(
            client.receive().await,
            DaemonMessage::Pong { seq: 44 }
        ));
        assert_eq!(
            rig.services
                .registry
                .get_session(self.id())
                .await
                .unwrap()
                .status,
            SessionStatus::Idle
        );
        // The real scheduler has read and booked the Idle then, not merely
        // queued it, before we move its injected clock to the deadline.
        while !rig.rows.is_empty() {
            tokio::task::yield_now().await;
        }
    }

    async fn input(self, client: &mut Client) {
        self.event(
            client,
            "input",
            json!({"text":"private fixture", "source":"interactive"}),
            Value::Null,
        )
        .await;
    }
}

async fn note(watch: &mut EventWatch, task: &TaskId, expected: &str) -> Arc<Envelope> {
    loop {
        let envelope = watch.next().await.unwrap().unwrap();
        if envelope.kind == "msg.sent"
            && envelope.body["task"] == task.to_string()
            && envelope.body["body"]
                .as_str()
                .is_some_and(|body| body.contains(expected))
        {
            return envelope;
        }
    }
}

async fn exercise(rig: &Rig, client: &mut Client, task: &TaskId, seat: Seat, reminders: bool) {
    let cursor = rig.org.status().unwrap();
    let before = Utc::now();
    let mut sent = rig.org.watch(vec!["msg.sent".into()], cursor).unwrap();
    // Synthetic Pi frames in the captured cumulative accounting shape:
    // 1.0 is its baseline, so the charged task delta must be only 0.25.
    seat.event(
        client,
        "context",
        json!({}),
        json!({"cost":1.0,"tokens":20}),
    )
    .await;
    seat.input(client).await;
    seat.event(
        client,
        "context",
        json!({}),
        json!({"cost":1.25,"tokens":25}),
    )
    .await;
    seat.end_turn(rig, client).await;
    let _ = rig.org.snapshot().await.unwrap(); // FIFO after all three one-way observations
    let first = rig.facts(cursor).await;
    let usage: Vec<_> = first
        .iter()
        .filter(|e| e.kind == "task.usage_observed")
        .collect();
    assert_eq!(usage.len(), 3, "{first:?}");
    for (fact, turn) in usage.iter().zip([false, true, false]) {
        assert_eq!(fact.body["task_id"], task.to_string());
        assert_eq!(fact.body["session_id"], seat.name);
        assert_eq!(fact.body["turn"], turn);
        assert!(fact.ts >= before && fact.ts <= Utc::now());
    }
    let budget = note(&mut sent, task, "crossed a budget limit").await;
    assert_eq!(budget.body["to"], "owner");
    eprintln!("{task} ({}) reached its ordinary budget note", seat.name);
    assert!(
        !first.iter().any(|e| e.kind == "task.reminded"),
        "reminder before delay"
    );
    advance(DELAY + Duration::from_millis(1)).await;
    if reminders {
        let reminder = note(&mut sent, task, "Your turn ended").await;
        assert_eq!(reminder.body["to"], format!("p/{}", seat.name));
        assert_eq!(
            reminder.ts - budget.ts,
            chrono::TimeDelta::milliseconds(1001)
        );
        // Simulate a successful ordinary receipt without touching a pane.
        let message_id = MessageId::new(reminder.seq);
        rig.run(OrgCommand::DeliveryAttempted {
            message_id,
            attempt: 1,
            pane: seat.pane.into(),
        })
        .await;
        rig.run(OrgCommand::Delivered {
            message_id,
            session_id: seat.id(),
            confirmation: "fixture receipt".into(),
        })
        .await;
        eprintln!("{task} ({}) was reminded once and received it", seat.name);
    }
    // A turn ending at the reminder's exact time is not a later turn.
    advance(Duration::from_millis(125)).await;
    seat.input(client).await;
    seat.end_turn(rig, client).await;
    advance(DELAY + Duration::from_millis(1)).await;
    if reminders {
        let flag = note(&mut sent, task, "ended two turns").await;
        assert_eq!(flag.body["to"], "owner");
        assert_eq!(flag.ts - budget.ts, chrono::TimeDelta::milliseconds(2127));
    }
    let read = client.get("task.get", json!({"task_id":task})).await;
    assert_eq!(read["task"]["state"], "assigned");
    assert_eq!(read["usage"]["turns"], 2, "{read}");
    assert_eq!(
        read["usage"]["cost"],
        json!({"microdollars":250000}),
        "{read}"
    );
}

// Breaks if the pass gates or replaces the scheduler, loses usage frames, or
// opens on a healthy status/earlier receipt after the actual fence was lost.
#[tokio::test(start_paused = true)]
async fn held_listener_preserves_usage_and_scheduler_across_fence_outcomes() {
    with_clock(async {
        for (reminders, healthy) in [(true, true), (true, false), (false, false)] {
            let mut rig = Rig::new().await;
            rig.run(OrgCommand::Adopt {
                agent_id: "p/other".parse().unwrap(),
                pane: OTHER.pane.into(),
                session_id: Some(OTHER.id()),
            })
            .await;
            let while_held = WORKER.setup(&rig).await;
            let after_outcome = OTHER.setup(&rig).await;
            let eligible = rig
                .task("Requires a proved fence", Address::Owner, None)
                .await;
            rig.services.reminder = reminders.then_some(ReminderSettings { delay: DELAY });
            rig.services.delivery_policy = Some(Ok(atm_org::delivery::DeliveryPolicy::default()));
            // Exercise the scheduler's durable queue and use the fixture's
            // delivery receipt; confirmed typing itself is not under test.
            rig.services.messages =
                Some(MessageHandle::disabled("private scheduler receipt fixture"));
            let mut server = rig.start().await;
            let cursor = rig.org.status().unwrap();
            let mut client = rig.connection("bypass").await;
            exercise(&rig, &mut client, &while_held, WORKER, reminders).await;
            assert_eq!(*server.pass.borrow(), Pass::Pending);

            drop(server.wake.take().unwrap());
            let fence = server.fence().await;
            assert!(
                *fence.value(),
                "real writer has already processed the wake and the fence"
            );
            let mut eligibility = rig.connection("must-wait").await;
            eligibility
                .request(
                    "task.assign",
                    json!({"task_id":eligible,"agent_id":"p/chief"}),
                    None,
                )
                .await;
            server.entered("must-wait", "task.assign", true).await;
            assert_eq!(*server.pass.borrow(), Pass::Pending);
            assert!(!rig
                .facts(cursor)
                .await
                .iter()
                .any(|e| e.kind == "task.assigned"));
            if healthy {
                fence.release();
                server.outcome(Pass::Incomplete).await;
                let row = eligibility.response("task.assign").await;
                assert_eq!(row["result"]["changed"], true, "{row}");
            } else {
                drop(fence); // Lose the genuine FIFO receipt, not writer health.
                server.outcome(Pass::Unavailable).await;
                unavailable(&eligibility.response("task.assign").await);
            }
            exercise(&rig, &mut client, &after_outcome, OTHER, reminders).await;
            if !healthy {
                eligibility
                    .request("task.assign", assign_params(&eligible), None)
                    .await;
                unavailable(&eligibility.response("task.assign").await);
            }
            assert_eq!(
                client.get("task.get", json!({"task_id":eligible})).await["task"]["state"],
                if healthy { "assigned" } else { "open" }
            );
            server.cleanup().await;
            let suffix = rig.facts(cursor).await;
            let assignments: Vec<_> = suffix
                .iter()
                .filter(|e| e.kind == "task.assigned")
                .collect();
            assert_eq!(assignments.len(), usize::from(healthy), "{assignments:?}");
            if let [assignment] = assignments.as_slice() {
                assert_eq!(assignment.body["task_id"], eligible.to_string());
            }
            for task in [while_held, after_outcome] {
                let count = |kind: &str| {
                    suffix
                        .iter()
                        .filter(|e| e.kind == kind && e.body["task_id"] == task.to_string())
                        .count()
                };
                assert_eq!(count("task.usage_observed"), 4);
                assert_eq!(count("task.reminded"), usize::from(reminders));
                assert_eq!(count("task.flagged"), usize::from(reminders));
                let notes: Vec<_> = suffix
                    .iter()
                    .filter(|e| e.kind == "msg.sent" && e.body["task"] == task.to_string())
                    .collect();
                assert_eq!(notes.len(), if reminders { 3 } else { 1 }, "{notes:?}");
                assert!(notes
                    .iter()
                    .all(|e| e.body["kind"] == "note" && e.body["post"].is_null()));
            }
            rig.cleanup().await;
        }
    })
    .await;
}
