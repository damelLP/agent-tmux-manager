//! Real writer and persisted task notice recovery fixtures.
use super::*;

#[path = "task_worker_boot_tests.rs"]
mod boot;
#[path = "task_worker_lapse_tests.rs"]
mod lapse;

// Just the append boundary is replaceable. Commands still enter through the
// real writer loop, and every acknowledged append uses the journal writer.
async fn notice_test_writer(
    path: &std::path::Path,
    fail_stamp: bool,
    refuse_append: impl Fn(&crate::eventlog::Envelope) -> bool + Send + 'static,
) -> (OrgHandle, CancellationToken, tokio::task::JoinHandle<()>) {
    use tokio::sync::{broadcast, watch};

    let ready = crate::org::storage::open(path.to_owned()).await.unwrap();
    let (requests, receive) = mpsc::channel(8);
    let (health, status) = watch::channel(Ok(ready.seq));
    let (committed, _) = broadcast::channel(8);
    let stop = CancellationToken::new();
    let actor = tokio::spawn(FAIL_NEXT_NOTICE_STAMP.scope(
        std::cell::Cell::new(fail_stamp),
        crate::org::actor::run(
            ready.state,
            receive,
            health,
            committed.clone(),
            stop.clone(),
            move |event| {
                let rejected = refuse_append(&event);
                let disk = ready.log.clone();
                async move {
                    if rejected {
                        Err(crate::eventlog::EventLogError::TimeoutBeforeHandover)
                    } else {
                        disk.append(event.ts, &event.kind, event.body).await
                    }
                }
            },
        ),
    ));
    let org = OrgHandle {
        requests,
        health: status,
        committed,
        reads: None,
    };
    (org, stop, actor)
}

pub(super) fn disk_facts(path: &std::path::Path, after: u64) -> Vec<crate::eventlog::Envelope> {
    crate::eventlog::read_from(path, crate::eventlog::Stream::Events, after)
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn stamp_only_error_logs_once_without_preventing_the_live_brief() {
    if crate::eventlog::test_support::isolated(
        "org::tasks::tests::durable::stamp_only_error_logs_once_without_preventing_the_live_brief",
    ) {
        return;
    }
    let (seed, source, stop) = org().await;
    let cursor = source.status().unwrap();
    let disk = tempfile::tempdir().unwrap();
    copy(seed.path(), disk.path());
    stop.cancel();
    let capture = tempfile::NamedTempFile::new().unwrap();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::sync::Mutex::new(capture.reopen().unwrap()))
            .finish(),
    );
    let (org, stop, writer) = notice_test_writer(disk.path(), true, |_| false).await;
    let result = TaskHandle::new(org.clone())
        .mutate(owner_caller(), assign)
        .await
        .unwrap();
    let facts = disk_facts(disk.path(), cursor);
    assert!(result.changed);
    assert!(
        matches!(result.notification, Some(Notification::Queued { message_id }) if message_id == MessageId::new(cursor + 3))
    );
    assert_eq!(
        facts.iter().map(|f| f.kind.as_str()).collect::<Vec<_>>(),
        ["task.assigned", "channel.posted", "msg.sent"]
    );
    assert!(
        facts[0].body.get("owes").is_none(),
        "stamp-only fault must leave the assignment unannotated"
    );
    assert!(facts[1].body.get("notice").is_none());
    assert_eq!(facts[1].body["kind"], "brief");
    assert_eq!(facts[2].body["to"], "p/worker");
    assert_eq!(facts[2].body["post"], format!("m{}", facts[1].seq));
    stop.cancel();
    writer.await.unwrap();
    drop(guard);
    let output = std::fs::read_to_string(capture.path()).unwrap();
    let warnings: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once("Could not stamp task notices "))
        .map(|(_, fields)| fields)
        .collect();
    assert_eq!(
        warnings,
        [format!("fact={} kind=task.assigned", cursor + 1)]
    );
}

async fn review_prefix(
    creator: Address,
    submit_review: bool,
) -> (
    tempfile::TempDir,
    OrgHandle,
    CancellationToken,
    TaskId,
    TaskId,
) {
    let rig = listed_org().await;
    let org = &rig.1;
    let now = chrono::Utc::now();
    let owner = TaskActor {
        who: Address::Owner,
        manager_of: None,
    };
    let work = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(TaskCreated {
                creator,
                ..created("Judged work".into())
            })),
            now,
        )
        .await
        .unwrap();
    let work: TaskId = format!("t{}", work[0].seq).parse().unwrap();
    let review = org
        .execute(
            OrgCommand::Task(TaskCommand::Create(TaskCreated {
                kind: TaskKind::Review,
                judges: Some(work.clone()),
                ..created("Review".into())
            })),
            now,
        )
        .await
        .unwrap();
    let review: TaskId = format!("t{}", review[0].seq).parse().unwrap();
    for (id, holder) in [(&work, "p/worker"), (&review, "p/lead")] {
        org.execute(
            OrgCommand::Task(TaskCommand::Assign {
                task_id: id.clone(),
                agent_id: holder.parse().unwrap(),
                by: owner.clone(),
            }),
            now,
        )
        .await
        .unwrap();
        if id == &work || submit_review {
            org.execute(
                OrgCommand::Task(TaskCommand::Submit {
                    task_id: id.clone(),
                    what: TaskSubmission::Result,
                    files: vec![],
                    by: TaskActor {
                        who: holder.parse().unwrap(),
                        manager_of: None,
                    },
                }),
                now,
            )
            .await
            .unwrap();
        }
    }
    org.execute(
        OrgCommand::Task(TaskCommand::StartReview {
            task_id: work.clone(),
            review_task: review.clone(),
            by: owner,
        }),
        now,
    )
    .await
    .unwrap();
    (rig.0, rig.1, rig.2, work, review)
}

#[tokio::test]
async fn only_the_first_dual_verdict_fact_can_owe_a_notice_even_when_the_second_is_unwritten() {
    use crate::org::task_notice_recovery::{self, Pass};
    for fail_second in [false, true] {
        let (seed, source, stop, work, review) = review_prefix(Address::Owner, true).await;
        let cursor = source.status().unwrap();
        let disk = tempfile::tempdir().unwrap();
        copy(seed.path(), disk.path());
        stop.cancel();
        let reject_review = review.to_string();
        let (org, stop, writer) = notice_test_writer(disk.path(), false, move |event| {
            fail_second && event.kind == "task.verdict" && event.body["task_id"] == reject_review
        })
        .await;
        let judged = work.clone();
        let used = review.clone();
        let result = TaskHandle::new(org.clone())
            .mutate(owner_caller(), move |by| TaskCommand::Verdict {
                task_id: judged,
                verdict: TaskVerdict::ChangesRequested,
                review_task: Some(used),
                note: None,
                by,
            })
            .await;
        let prefix = disk_facts(disk.path(), cursor);
        assert_eq!(prefix[0].kind, "task.verdict");
        assert_eq!(prefix[0].body["task_id"], work.to_string());
        let slots = prefix[0].body["owes"]
            .as_array()
            .expect("first committed verdict must have a frozen answer");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0]["to"], "p/worker");
        assert_eq!(slots[0]["purpose"], "answer");
        let key = NoticeKey {
            fact: cursor + 1,
            slot: 0,
        };
        assert_eq!(prefix[0].seq, key.fact);
        if fail_second {
            assert!(matches!(
                result,
                Err(TaskError::Verdict { task_id, review_task, source })
                    if task_id == work && review_task == review && matches!(*source, OrgServiceError::Timeout)
            ));
            assert_eq!(prefix.len(), 1);
            let state = org.snapshot().await.unwrap();
            assert_eq!(
                state.task(&work).unwrap().state,
                TaskState::ChangesRequested
            );
            assert_eq!(state.task(&review).unwrap().state, TaskState::Submitted);
            assert!(state.notice_post(key).is_none());
        } else {
            let result = result.unwrap();
            assert!(result.changed);
            assert!(
                matches!(result.notification, Some(Notification::Queued { message_id }) if message_id.seq() == cursor + 5)
            );
            assert_eq!(
                prefix.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
                [
                    "task.verdict",
                    "task.verdict",
                    "task.cost_recorded",
                    "channel.posted",
                    "msg.sent"
                ]
            );
            assert_eq!(prefix[1].body["task_id"], review.to_string());
            assert!(prefix[1].body.get("owes").is_none());
            assert_eq!(prefix[3].body["notice"], serde_json::to_value(key).unwrap());
            assert_eq!(prefix[4].body["post"], format!("m{}", prefix[3].seq));
        }
        let restart = tempfile::tempdir().unwrap();
        copy(disk.path(), restart.path());
        stop.cancel();
        writer.await.unwrap();
        let stop = CancellationToken::new();
        let live = OrgHandle::open(restart.path().into(), stop.clone()).await;
        let head = live.status().unwrap();
        assert_eq!(
            task_notice_recovery::run(
                live.clone(),
                tokio::time::Instant::now(),
                stop.child_token()
            )
            .await,
            Pass::Finished
        );
        let recovered = disk_facts(restart.path(), cursor);
        assert_eq!(&recovered[..prefix.len()], prefix.as_slice());
        if fail_second {
            let tail = &recovered[prefix.len()..];
            assert_eq!(
                tail.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
                ["channel.posted", "msg.sent"]
            );
            assert_eq!(tail[0].body["notice"], serde_json::to_value(key).unwrap());
            assert_eq!(tail[1].body["post"], format!("m{}", tail[0].seq));
            assert_eq!(
                live.snapshot().await.unwrap().task(&review).unwrap().state,
                TaskState::Submitted
            );
            assert_eq!(live.status().unwrap(), head + 2);
        } else {
            assert_eq!(live.status().unwrap(), head);
        }
        stop.cancel();
    }
}
