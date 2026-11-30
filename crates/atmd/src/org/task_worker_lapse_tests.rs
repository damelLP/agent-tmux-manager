//! An independently observed return must suppress an old loss forever.
use super::*;

#[tokio::test]
async fn a_return_before_sample_permanently_lapses_the_old_loss_across_boots() {
    use crate::org::{
        task_notice_recovery::{self, Pass},
        Request,
    };
    let (seed, org, stop) = org().await;
    let now = chrono::Utc::now();
    for (name, pane) in [("p/next", "%2"), ("p/third", "%3")] {
        org.execute(
            OrgCommand::Adopt {
                agent_id: name.parse().unwrap(),
                pane: pane.into(),
                session_id: None,
            },
            now,
        )
        .await
        .unwrap();
    }
    let owner = || TaskActor {
        who: Address::Owner,
        manager_of: None,
    };
    org.execute(OrgCommand::Task(assign(owner())), now)
        .await
        .unwrap();
    let cursor = org.status().unwrap();
    let (requests, mut receive) = mpsc::channel(8);
    let proxy = OrgHandle {
        requests,
        ..org.clone()
    };
    let (reached_sample, sample) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let forward = org.clone();
    let forwarding = tokio::spawn(async move {
        let mut hold = Some((reached_sample, wait));
        let mut committed = false;
        while let Some(request) = receive.recv().await {
            if committed && matches!(&request, Request::Snapshot(_)) {
                if let Some((signal, wait)) = hold.take() {
                    signal.send(()).unwrap();
                    wait.await.unwrap();
                }
            }
            committed |= matches!(&request, Request::Execute { .. });
            forward.submit(request).unwrap();
        }
    });
    let first = tokio::spawn(execute_mutation(
        proxy,
        owner_caller(),
        |by| TaskCommand::Assign {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/next".parse().unwrap(),
            by,
        },
        |content| async move {
            assert_eq!(content.to.to_string(), "p/next");
            assert_eq!(content.kind, MessageKind::Brief);
            Err(TaskError::Timeout)
        },
    ));
    sample.await.unwrap();
    let first_facts = disk_facts(seed.path(), cursor);
    assert_eq!(first_facts.len(), 1);
    assert_eq!(first_facts[0].body["owes"][1]["purpose"], "lost");
    assert_eq!(first_facts[0].body["owes"][1]["to"], "p/worker");
    let old = NoticeKey {
        fact: first_facts[0].seq,
        slot: 1,
    };
    org.execute(OrgCommand::Task(assign(owner())), now)
        .await
        .unwrap();
    release.send(()).unwrap();
    assert!(first.await.unwrap().unwrap().changed);
    forwarding.await.unwrap();
    let initial = disk_facts(seed.path(), cursor);
    assert_eq!(
        initial.iter().map(|f| f.kind.as_str()).collect::<Vec<_>>(),
        ["task.assigned", "task.assigned"]
    );
    let live = tempfile::tempdir().unwrap();
    copy(seed.path(), live.path());
    stop.cancel();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(live.path().into(), stop.clone()).await;
    assert_eq!(
        task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
            .await,
        Pass::Finished
    );
    let after_return = disk_facts(live.path(), cursor);
    assert_eq!(
        after_return.len(),
        4,
        "the brief stays eligible but the return must lapse the old loss"
    );
    assert_eq!(&after_return[..2], initial.as_slice());
    assert_eq!(after_return[2].kind, "channel.posted");
    assert_eq!(
        after_return[2].body["notice"],
        serde_json::json!({"fact": old.fact, "slot": 0})
    );
    assert_eq!(after_return[3].kind, "msg.sent");
    assert_eq!(after_return[3].body["to"], "p/next");
    assert_eq!(
        after_return[3].body["post"],
        format!("m{}", after_return[2].seq)
    );
    let third = execute_mutation(
        org.clone(),
        owner_caller(),
        |by| TaskCommand::Assign {
            task_id: "t3".parse().unwrap(),
            agent_id: "p/third".parse().unwrap(),
            by,
        },
        |_| async { Err(TaskError::Timeout) },
    )
    .await
    .unwrap();
    assert!(third.changed);
    let fact = org.status().unwrap();
    assert_eq!(fact, cursor + 5);
    let current = NoticeKey { fact, slot: 1 };
    let newest = disk_facts(live.path(), fact - 1);
    assert_eq!(newest[0].body["owes"][1]["purpose"], "lost");
    assert_eq!(newest[0].body["owes"][1]["to"], "p/worker");
    let next = tempfile::tempdir().unwrap();
    copy(live.path(), next.path());
    stop.cancel();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(next.path().into(), stop.clone()).await;
    assert_eq!(
        task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
            .await,
        Pass::Finished
    );
    let state = org.snapshot().await.unwrap();
    assert!(state.notice_slot(old).is_some());
    assert!(state.notice_post(old).is_none());
    assert_eq!(state.owed_notices(None, None).count(), 0);
    let records = disk_facts(next.path(), fact);
    assert_eq!(
        records.iter().map(|f| f.kind.as_str()).collect::<Vec<_>>(),
        ["channel.posted", "msg.sent", "channel.posted", "msg.sent"]
    );
    assert_eq!(
        records[0].body["notice"],
        serde_json::json!({"fact": fact, "slot": 0})
    );
    assert_eq!(records[1].body["to"], "p/third");
    assert_eq!(records[1].body["post"], format!("m{}", records[0].seq));
    assert_eq!(
        records[2].body["notice"],
        serde_json::to_value(current).unwrap()
    );
    assert_eq!(records[3].body["to"], "p/worker");
    assert_eq!(records[3].body["post"], format!("m{}", records[2].seq));
    assert_eq!(state.notice_post(current).unwrap().id.seq(), records[2].seq);
    let final_boot = tempfile::tempdir().unwrap();
    copy(next.path(), final_boot.path());
    stop.cancel();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(final_boot.path().into(), stop.clone()).await;
    let before = org.status().unwrap();
    assert_eq!(
        task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
            .await,
        Pass::Finished
    );
    assert_eq!(org.status().unwrap(), before);
    assert_eq!(disk_facts(final_boot.path(), fact), records);
    stop.cancel();
}
