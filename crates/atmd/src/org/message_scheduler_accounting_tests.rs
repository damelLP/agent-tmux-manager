//! Failure parity for a round entered with a committed but unaccounted attempt.

use super::*;
use crate::{
    eventlog::{EventLogError, OrgSequence},
    org::{messages::spawn_service_for_test, OrgHandle, OrgServiceError},
};
use std::{future::Future, task::Poll};

const PENDING_NOTICE: &str = "notice already awaiting accounting";
const UNHEALTHY: &str = "writer became unhealthy";

fn wait_to_account(job: &mut Job, id: MessageId) {
    job.unaccounted = Some(Unaccounted {
        id,
        before: None,
        recovery: false,
        error: Some(("executor reply lost".into(), false, DeliveryPhase::Waiting)),
    });
    job.pending_notice = Some(note(PENDING_NOTICE.into()));
}

fn accounting_effects() -> Effects {
    Effects {
        deliver: Arc::new(|_, _, _| panic!("accounting must not paste")),
        observe: Arc::new(|_, _| panic!("accounting must not observe")),
        retract: no_retract(),
    }
}

fn assert_blocked(job: &Job, id: MessageId, seq: u64) {
    let attempt = job.unaccounted.as_ref().expect("attempt must survive");
    assert_eq!(attempt.id, id);
    assert_eq!(attempt.before, None);
    assert!(!attempt.recovery);
    assert_eq!(
        attempt.error.as_ref().unwrap(),
        &(
            String::from("executor reply lost"),
            false,
            DeliveryPhase::Waiting
        )
    );
    let progress = job.service.board.progress(id);
    assert_eq!(progress.phase, Some(DeliveryPhase::Blocked));
    assert!(progress
        .reason
        .unwrap()
        .starts_with("input outcome is not accounted for:"));
    assert_eq!(job.pending_notice.as_ref().unwrap().body, PENDING_NOTICE);
    let snapshot = job.service.rt.history.snapshot(id, utc()).unwrap();
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.message.last_attempt.unwrap().attempt, 1);
    assert_eq!(snapshot.last_attempt_seq, Some(seq));
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
}

fn assert_unavailable(error: MessageError, want: &str) {
    assert!(
        matches!(&error, MessageError::Organisation(OrgServiceError::Unavailable(cause)) if cause == want),
        "expected organisation unavailable ({want}), got {error}"
    );
}

// Unlike awaiting a timeout on a paused runtime, a single poll cannot silently
// advance the clock past the intended deadline or turn a missed reply into one.
async fn failed_now(round: impl Future<Output = Result<Next, MessageError>>) -> MessageError {
    let mut round = std::pin::pin!(round);
    std::future::poll_fn(|cx| match round.as_mut().poll(cx) {
        Poll::Ready(Err(error)) => Poll::Ready(error),
        Poll::Ready(Ok(_)) => panic!("accounting succeeded despite the fault"),
        Poll::Pending => panic!("accounting is still pending"),
    })
    .await
}

// A test receiver controls FIFO admission/reply faults. Retain the original
// real fold and hold; this service gets no events and starts no recipient job.
async fn job_with_org(rig: &mut ManualJob, org: OrgHandle, id: MessageId) -> Job {
    let mut rt = rig.job.service.rt.clone();
    rt.org = org;
    let (feed, events) = broadcast::channel(1);
    let (messages, task) = spawn_service_for_test(rt, events, 0, None);
    let service = messages.service().unwrap();
    guarded(service.ready()).await.unwrap();
    // Keep the source open until cancellation, rather than failing the fold.
    rig.tasks.push(tokio::spawn(async move {
        task.await.unwrap();
        drop(feed);
    }));
    let mut job = Job::new(service, accounting_effects(), worker());
    wait_to_account(&mut job, id);
    job
}

#[tokio::test(start_paused = true)]
async fn accounting_admission_rejections_keep_attempt_blocked() {
    let (mut rig, id, scope) = ManualJob::recovery_original().await;
    let seq = scope.attempt_seq;
    let (requests, receive) = mpsc::channel(1);
    let (health, status) = watch::channel(Ok(seq));
    let org = OrgHandle {
        requests: requests.clone(),
        health: status,
        ..rig.job.service.rt.org.clone()
    };
    let mut job = job_with_org(&mut rig, org, id).await;
    let mut queued = job.service.board.queued.subscribe();
    let records = rig.journal.lock().unwrap().len();

    let _ = health.send_replace(Err(UNHEALTHY.into()));
    assert_unavailable(failed_now(job.round(&mut queued)).await, UNHEALTHY);
    assert!(receive.is_empty(), "unhealthy writer must not admit");
    assert_blocked(&job, id, seq);

    let _ = health.send_replace(Ok(seq));
    let slot = requests.try_reserve().unwrap();
    assert_unavailable(
        failed_now(job.round(&mut queued)).await,
        "organisation queue: no available capacity",
    );
    drop(slot);
    assert!(receive.is_empty());
    assert_blocked(&job, id, seq);

    drop(receive);
    assert_unavailable(
        failed_now(job.round(&mut queued)).await,
        "organisation queue: channel closed",
    );
    assert_blocked(&job, id, seq);
    assert_eq!(rig.journal.lock().unwrap().len(), records);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn accounting_closed_reply_uses_current_health_or_stopped_fallback() {
    let (mut rig, id, scope) = ManualJob::recovery_original().await;
    let seq = scope.attempt_seq;
    let (requests, mut receive) = mpsc::channel(1);
    let (health, status) = watch::channel(Ok(seq));
    let org = OrgHandle {
        requests,
        health: status,
        ..rig.job.service.rt.org.clone()
    };
    let mut job = job_with_org(&mut rig, org, id).await;
    let mut queued = job.service.board.queued.subscribe();
    let records = rig.journal.lock().unwrap().len();
    for (state, want) in [
        (Ok(seq), "organisation actor stopped"),
        (Err(UNHEALTHY.into()), UNHEALTHY),
    ] {
        let mut round = Box::pin(job.round(&mut queued));
        poll_pending(round.as_mut()).await;
        let request = receive.try_recv().unwrap();
        let _ = health.send_replace(state);
        drop(request);
        assert_unavailable(failed_now(round).await, want);
        assert_blocked(&job, id, seq);
    }
    assert!(receive.is_empty());
    assert_eq!(rig.journal.lock().unwrap().len(), records);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn accounting_status_and_fold_errors_after_writer_reply_keep_attempt_blocked() {
    let (mut rig, id, scope) = ManualJob::recovery_original().await;
    let seq = scope.attempt_seq;
    let real = rig.job.service.rt.org.clone();
    let (requests, mut receive) = mpsc::channel(1);
    let (health, status) = watch::channel(Ok(seq));
    let org = OrgHandle {
        requests,
        health: status,
        ..real.clone()
    };
    let mut job = job_with_org(&mut rig, org, id).await;
    let mut queued = job.service.board.queued.subscribe();
    let records = rig.journal.lock().unwrap().len();
    let invalid = OrgSequence::MAX + 1;
    for state in [Err(UNHEALTHY.into()), Ok(invalid)] {
        let _ = health.send_replace(Ok(seq));
        let mut round = Box::pin(job.round(&mut queued));
        poll_pending(round.as_mut()).await;
        real.requests.try_send(receive.try_recv().unwrap()).unwrap();
        // A following ordinary snapshot proves the real writer answered.
        guarded(real.snapshot()).await.unwrap();
        assert_eq!(real.status().unwrap(), seq);
        let unavailable = state.is_err();
        let _ = health.send_replace(state);
        let error = failed_now(round).await;
        if unavailable {
            assert_unavailable(error, UNHEALTHY);
        } else {
            assert!(matches!(error, MessageError::Conflict(cause)
                if cause == format!("sequence {invalid} is outside the organisation journal")));
        }
        assert_blocked(&job, id, seq);
    }
    assert!(receive.is_empty());
    assert_eq!(rig.journal.lock().unwrap().len(), records);
    rig.stop().await;
}

fn later_project() -> OrgCommand {
    OrgCommand::RegisterProject {
        project_id: "later".parse().unwrap(),
        root: "/later".into(),
        move_root: false,
    }
}

#[tokio::test(start_paused = true)]
async fn accounting_queued_behind_fatal_writer_exit_reports_the_cause() {
    let (mut rig, id, scope) = ManualJob::recovery_original().await;
    let seq = scope.attempt_seq;
    wait_to_account(&mut rig.job, id);
    rig.job.effects = accounting_effects();
    let org = rig.job.service.rt.org.clone();
    let mut published = org.committed.subscribe();
    let release = rig.gate.clone().acquire_owned().await.unwrap();
    while rig.appends.try_recv().is_ok() {}
    let fault = EventLogError::TimeoutAfterHandover;
    let cause = fault.to_string();
    *rig.fault.lock().unwrap() = Some(fault);
    let records = rig.journal.lock().unwrap().len();
    let mut write = Box::pin(org.execute(later_project(), utc()));
    poll_pending(write.as_mut()).await;
    guarded(rig.appends.recv()).await.unwrap();
    let mut queued = rig.job.service.board.queued.subscribe();
    let mut round = Box::pin(rig.job.round(&mut queued));
    poll_pending(round.as_mut()).await;
    assert_eq!(org.requests.capacity(), org.requests.max_capacity() - 1);
    drop(release);
    assert!(
        matches!(guarded(write).await, Err(OrgServiceError::Unavailable(reason))
        if reason == cause)
    );
    guarded(org.requests.closed()).await;
    assert_unavailable(failed_now(round).await, &cause);
    assert_blocked(&rig.job, id, seq);
    assert!(matches!(
        published.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(
        rig.journal.lock().unwrap().len(),
        records + 1,
        "only the uncertain append reached the journal"
    );
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn accounting_reply_timeout_and_abandonment_leave_the_writer_usable() {
    let (mut rig, id, scope) = ManualJob::recovery_original().await;
    let seq = scope.attempt_seq;
    wait_to_account(&mut rig.job, id);
    rig.job.effects = accounting_effects();
    let org = rig.job.service.rt.org.clone();
    let release = rig.gate.clone().acquire_owned().await.unwrap();
    while rig.appends.try_recv().is_ok() {}
    let records = rig.journal.lock().unwrap().len();
    let mut write = Box::pin(org.execute(later_project(), utc()));
    poll_pending(write.as_mut()).await;
    guarded(rig.appends.recv()).await.unwrap();
    let mut queued = rig.job.service.board.queued.subscribe();
    let start = Instant::now();
    let mut round = Box::pin(rig.job.round(&mut queued));
    poll_pending(round.as_mut()).await;
    let capacity = org.requests.max_capacity();
    assert_eq!(org.requests.capacity(), capacity - 1);
    // Await a timer at each boundary so the paused driver services elapsed
    // deadlines before the single poll; advance() alone need not do that.
    tokio::time::sleep_until(start + Duration::from_millis(4_990)).await;
    poll_pending(round.as_mut()).await;
    tokio::time::sleep_until(start + Duration::from_millis(5_010)).await;
    assert!(matches!(
        failed_now(round).await,
        MessageError::Organisation(OrgServiceError::Timeout)
    ));
    assert_blocked(&rig.job, id, seq);
    assert_eq!(rig.journal.lock().unwrap().len(), records);

    let mut abandoned = Box::pin(rig.job.round(&mut queued));
    poll_pending(abandoned.as_mut()).await;
    assert_eq!(org.requests.capacity(), capacity - 2);
    drop(abandoned);
    assert_eq!(org.status().unwrap(), seq);
    drop(release);
    let committed = guarded(write).await.unwrap();
    assert_eq!(committed.last().unwrap().seq, seq + 1);
    let snapshot = guarded(org.snapshot()).await.unwrap();
    assert_eq!(
        snapshot.message(&id).unwrap().status,
        DeliveryStatus::Delivering
    );
    assert_eq!(org.requests.capacity(), capacity);
    assert!(matches!(
        guarded(rig.job.round(&mut queued)).await.unwrap(),
        Next::Again
    ));
    assert!(rig.job.unaccounted.is_none());
    assert_eq!(
        rig.job.service.rt.history.snapshot(id, utc()).unwrap().hold,
        Some(ExecutorHold::InputOutcomeUnknown)
    );
    assert_eq!(rig.journal.lock().unwrap().len(), records + 1);
    rig.stop().await;
}

#[tokio::test(start_paused = true)]
async fn accounting_fold_timeout_includes_time_spent_waiting_for_the_writer() {
    let (mut rig, id) = relayed_accounting_message().await;
    let events = guarded(rig.org.execute(
        OrgCommand::DeliveryAttempted {
            message_id: id,
            attempt: 1,
            pane: "%1".into(),
        },
        utc(),
    ))
    .await
    .unwrap();
    let s = events.last().unwrap().seq;
    rig.relay();
    rig.folded(s).await;
    rig.rt
        .history
        .record(
            HistoryUpdate::Held {
                id,
                attempt_seq: s,
                hold: ExecutorHold::InputOutcomeUnknown,
            },
            utc(),
        )
        .unwrap();
    let service = rig.messages.service().unwrap();
    let mut queued = service.board.queued.subscribe();
    let mut job = Job::new(service, accounting_effects(), worker());
    wait_to_account(&mut job, id);

    rig.hold();
    let org = rig.org.clone();
    let mut write = Box::pin(org.execute(later_project(), utc()));
    poll_pending(write.as_mut()).await;
    let t = rig.entered().await;
    assert_eq!(t, s + 1);
    let start = Instant::now();
    let mut round = Box::pin(job.round(&mut queued));
    poll_pending(round.as_mut()).await;
    assert_eq!(org.requests.capacity(), org.requests.max_capacity() - 1);
    tokio::time::advance(Duration::from_secs(4)).await;
    poll_pending(round.as_mut()).await;
    rig.release();
    assert_eq!(guarded(write).await.unwrap().last().unwrap().seq, t);
    // A following real snapshot confirms the accounting reply is ready before
    // the inner deadline; do not relay the later writer commit to history.
    guarded(org.snapshot()).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(4));
    poll_pending(round.as_mut()).await;
    poll_pending(Box::pin(rig.rt.history.folded(t)).as_mut()).await;

    tokio::time::sleep_until(start + Duration::from_millis(8_990)).await;
    poll_pending(round.as_mut()).await;
    tokio::time::sleep_until(start + Duration::from_millis(9_010)).await;
    assert!(matches!(failed_now(round).await, MessageError::Timeout));
    assert_blocked(&job, id, s);
    assert_eq!(org.status().unwrap(), t, "no notice or other write");

    rig.relay();
    rig.folded(t).await;
    assert!(matches!(
        guarded(job.round(&mut queued)).await.unwrap(),
        Next::Again
    ));
    assert!(job.unaccounted.is_none());
    assert_eq!(org.status().unwrap(), t);
    rig.cancel.cancel();
    guarded(org.requests.closed()).await;
    guarded(&mut rig.task).await.unwrap();
}
