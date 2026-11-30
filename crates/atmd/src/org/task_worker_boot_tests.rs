//! Boot post/wake evidence and late-reader identity.
use super::*;

#[tokio::test]
async fn restart_repairs_the_wake_of_a_paid_slot_and_only_posts_when_no_post_was_written() {
    use crate::org::{
        channel_post::repair,
        task_notice_recovery::{self, Pass},
    };
    for seam in [NoticeSeam::PostReceiptLost, NoticeSeam::PostNotWritten] {
        let (dir, org, stop) = listed_org().await;
        let cursor = org.status().unwrap();
        let result = mutate_at_notice_seam(&org, seam, owner_caller(), assign).await;
        assert!(result.changed);
        assert!(
            matches!(result.notification, Some(Notification::Unconfirmed { error }) if error.code == "timeout")
        );
        let prefix = disk_facts(dir.path(), cursor);
        let paid = matches!(seam, NoticeSeam::PostReceiptLost);
        let want = if paid {
            &["task.assigned", "channel.posted"][..]
        } else {
            &["task.assigned"][..]
        };
        assert_eq!(
            prefix.iter().map(|f| f.kind.as_str()).collect::<Vec<_>>(),
            want
        );
        let key = NoticeKey {
            fact: prefix[0].seq,
            slot: 0,
        };
        let live = tempfile::tempdir().unwrap();
        copy(dir.path(), live.path());
        stop.cancel();
        let stop = CancellationToken::new();
        let org = OrgHandle::open(live.path().into(), stop.clone()).await;
        let before = org.snapshot().await.unwrap();
        assert_eq!(before.messages().count(), 0);
        if paid {
            assert_eq!(
                before.notice_post(key).map(|post| post.id.seq()),
                Some(prefix[1].seq),
                "the persisted keyed post pays even without a receipt or wake"
            );
        } else {
            assert!(before.notice_post(key).is_none());
        }
        assert_eq!(before.owed_notices(None, None).count(), usize::from(!paid));
        let head = org.status().unwrap();
        assert_eq!(
            task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
                .await,
            Pass::Finished
        );
        assert_eq!(org.status().unwrap(), head + if paid { 0 } else { 2 });
        let now = chrono::Utc::now();
        assert_eq!(repair(&org, now, false).await.unwrap(), usize::from(paid));
        assert_eq!(repair(&org, now, false).await.unwrap(), 0);
        let after = disk_facts(live.path(), cursor);
        assert_eq!(&after[..prefix.len()], prefix.as_slice());
        assert_eq!(
            after.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["task.assigned", "channel.posted", "msg.sent"]
        );
        assert_eq!(after[1].body["notice"], serde_json::to_value(key).unwrap());
        assert_eq!(after[2].body["post"], format!("m{}", after[1].seq));
        assert_eq!(after[2].body["to"], "p/worker");
        assert_eq!(
            org.snapshot()
                .await
                .unwrap()
                .owed_notices(None, None)
                .count(),
            0
        );
        stop.cancel();
    }
}

#[tokio::test]
async fn late_verdict_holder_gets_an_unkeyed_answer_without_paying_the_earlier_holders_key() {
    let (dir, org, stop) = verdict_org().await;
    org.execute(
        OrgCommand::Adopt {
            agent_id: "p/lead".parse().unwrap(),
            pane: "%2".into(),
            session_id: None,
        },
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let cursor = org.status().unwrap();
    let result = mutate_at_notice_seam(
        &org,
        NoticeSeam::VerdictToLaterHolder,
        owner_caller(),
        |by| verdict(by, TaskVerdict::Accepted),
    )
    .await;
    assert!(result.changed);
    assert!(
        matches!(result.notification, Some(Notification::Queued { message_id }) if message_id.seq() == cursor + 5)
    );
    let facts = disk_facts(dir.path(), cursor);
    assert_eq!(
        facts.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        [
            "task.verdict",
            "task.assigned",
            "task.state_changed",
            "channel.posted",
            "msg.sent"
        ]
    );
    assert_eq!(facts[0].body["owes"].as_array().unwrap().len(), 1);
    assert_eq!(facts[0].body["owes"][0]["to"], "p/worker");
    assert_eq!(facts[0].body["owes"][0]["purpose"], "answer");
    assert!(facts[3].body.get("notice").is_none());
    assert_eq!(facts[3].body["kind"], "answer");
    assert_eq!(facts[3].body["wake"], serde_json::json!(["p/lead"]));
    assert_eq!(facts[4].body["post"], format!("m{}", facts[3].seq));
    assert_eq!(facts[4].body["to"], "p/lead");
    let state = org.snapshot().await.unwrap();
    let key = NoticeKey {
        fact: facts[0].seq,
        slot: 0,
    };
    assert!(state.notice_slot(key).is_some());
    assert!(state.notice_post(key).is_none());
    assert_eq!(
        state.owed_notices(None, None).count(),
        0,
        "the old answer lapsed on reassignment"
    );
    stop.cancel();
}

#[tokio::test]
async fn one_boot_pays_both_slots_to_the_same_reader_as_distinct_posts_and_wakes() {
    use crate::org::task_notice_recovery::{self, Pass};
    let (dir, org, stop, work, review) = review_prefix("p/lead".parse().unwrap(), false).await;
    let cursor = org.status().unwrap();
    let judged = work.clone();
    let result = execute_mutation(
        org.clone(),
        owner_caller(),
        move |by| TaskCommand::SetState {
            task_id: judged,
            state: TaskState::Cancelled,
            reason: None,
            by,
        },
        |_| async { Err(TaskError::Timeout) },
    )
    .await
    .unwrap();
    assert!(result.changed);
    let prefix = disk_facts(dir.path(), cursor);
    assert_eq!(prefix.len(), 1);
    let fact = cursor + 1;
    assert_eq!(prefix[0].seq, fact);
    let slots = prefix[0].body["owes"].as_array().unwrap();
    assert_eq!(
        slots.len(),
        3,
        "the same reader needs both linked-task slots"
    );
    let expected = [
        (0, &work, "p/worker", "lost"),
        (1, &work, "p/lead", "changed"),
        (2, &review, "p/lead", "review_superseded"),
    ];
    let live = tempfile::tempdir().unwrap();
    copy(dir.path(), live.path());
    stop.cancel();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(live.path().into(), stop.clone()).await;
    assert_eq!(
        task_notice_recovery::run(org.clone(), tokio::time::Instant::now(), stop.child_token())
            .await,
        Pass::Finished
    );
    let records = disk_facts(live.path(), fact);
    assert_eq!(records.len(), 6);
    let (pairs, remainder) = records.as_chunks::<2>();
    assert!(remainder.is_empty());
    for ((slot, task, reader, purpose), (stamp, pair)) in
        expected.into_iter().zip(slots.iter().zip(pairs))
    {
        let key = NoticeKey { fact, slot };
        assert_eq!(stamp["task"], task.to_string());
        assert_eq!(stamp["to"], reader);
        assert_eq!(stamp["purpose"], purpose);
        assert_eq!(pair[0].kind, "channel.posted");
        assert_eq!(pair[0].body["task"], task.to_string());
        assert_eq!(pair[0].body["notice"], serde_json::to_value(key).unwrap());
        assert_eq!(pair[1].kind, "msg.sent");
        assert_eq!(pair[1].body["to"], reader);
        assert_eq!(pair[1].body["post"], format!("m{}", pair[0].seq));
    }
    assert_eq!(
        org.snapshot()
            .await
            .unwrap()
            .owed_notices(None, None)
            .count(),
        0
    );
    let third = tempfile::tempdir().unwrap();
    copy(live.path(), third.path());
    stop.cancel();
    let stop = CancellationToken::new();
    let again = OrgHandle::open(third.path().into(), stop.clone()).await;
    assert_eq!(
        task_notice_recovery::run(
            again.clone(),
            tokio::time::Instant::now(),
            stop.child_token()
        )
        .await,
        Pass::Finished
    );
    assert_eq!(disk_facts(third.path(), fact), records);
    stop.cancel();
}
